use async_trait::async_trait;
use jiff::Timestamp;
use sqlx::{SqliteConnection, SqlitePool};
use std::time::Duration;

use super::{PasswordResetStore, ResetAccount, ResetTokenDigest};

/// Connect an application's own account schema to the bundled SQLite reset store.
/// Implement both callbacks using the supplied connection and transaction.
#[async_trait]
pub trait SqlitePasswordResetAccounts: Send + Sync + 'static {
    /// Resolve an eligible account by email, using the application's normal
    /// canonicalization and returning the address stored on that account.
    async fn find_reset_account(
        &self,
        connection: &mut SqliteConnection,
        email: &str,
    ) -> sqlx::Result<Option<ResetAccount>>;

    /// Update the password only if the account remains eligible and the revision
    /// matches. Advance the account's revision with the update. Return `false`
    /// when the account changed or is no longer eligible. The store rolls back
    /// on `false` or error. Session revocation may use the same transaction.
    async fn replace_password(
        &self,
        connection: &mut SqliteConnection,
        account_id: i64,
        credential_version: i64,
        password_hash: &str,
    ) -> sqlx::Result<bool>;
}

/// Stores one reset token digest per account in the account database.
pub struct SqlitePasswordResetStore<A> {
    pool: SqlitePool,
    accounts: A,
}

impl<A: SqlitePasswordResetAccounts> SqlitePasswordResetStore<A> {
    /// Ensure the reset token table exists. Use the pool for the persistent
    /// accounts database. Configure a busy timeout for concurrent writes.
    pub async fn new(pool: SqlitePool, accounts: A) -> sqlx::Result<Self> {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS rf_password_reset_tokens (
                account_id INTEGER PRIMARY KEY,
                credential_version INTEGER NOT NULL,
                digest BLOB UNIQUE CHECK (digest IS NULL OR length(digest) = 32),
                issued_at INTEGER NOT NULL,
                expires_at INTEGER NOT NULL
            )",
        )
        .execute(&pool)
        .await?;
        Ok(Self { pool, accounts })
    }

    /// Delete expired rows. The application can call this from scheduled maintenance.
    pub async fn prune_expired(&self) -> sqlx::Result<u64> {
        let result = sqlx::query("DELETE FROM rf_password_reset_tokens WHERE expires_at <= ?")
            .bind(Timestamp::now().as_second())
            .execute(&self.pool)
            .await?;
        Ok(result.rows_affected())
    }
}

#[async_trait]
impl<A: SqlitePasswordResetAccounts> PasswordResetStore for SqlitePasswordResetStore<A> {
    async fn issue(
        &self,
        email: &str,
        digest: &ResetTokenDigest,
        lifetime: Duration,
        minimum_interval: Duration,
    ) -> anyhow::Result<Option<String>> {
        anyhow::ensure!(
            lifetime >= minimum_interval && minimum_interval.as_secs() > 0,
            "reset lifetime must cover the throttle interval"
        );
        let lifetime = i64::try_from(lifetime.as_secs())?;
        let interval = i64::try_from(minimum_interval.as_secs())?;
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let Some(account) = self
            .accounts
            .find_reset_account(&mut transaction, email)
            .await?
        else {
            transaction.rollback().await?;
            return Ok(None);
        };

        let now = Timestamp::now().as_second();
        let expires_at = now
            .checked_add(lifetime)
            .ok_or_else(|| anyhow::anyhow!("reset expiry exceeds timestamp range"))?;
        let threshold = now
            .checked_sub(interval)
            .ok_or_else(|| anyhow::anyhow!("reset cooldown exceeds timestamp range"))?;
        let result = sqlx::query(
            "INSERT INTO rf_password_reset_tokens (account_id, credential_version, digest, issued_at, expires_at)
             VALUES (?, ?, ?, ?, ?)
             ON CONFLICT(account_id) DO UPDATE SET
                credential_version = excluded.credential_version,
                digest = excluded.digest,
                issued_at = excluded.issued_at,
                expires_at = excluded.expires_at
             WHERE rf_password_reset_tokens.issued_at <= ?",
        )
        .bind(account.id)
        .bind(account.credential_version)
        .bind(digest.as_bytes().as_slice())
        .bind(now)
        .bind(expires_at)
        .bind(threshold)
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok((result.rows_affected() == 1).then_some(account.email))
    }

    async fn is_active(&self, digest: &ResetTokenDigest) -> anyhow::Result<bool> {
        let active = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM rf_password_reset_tokens WHERE digest = ? AND expires_at > ?)",
        )
        .bind(digest.as_bytes().as_slice())
        .bind(Timestamp::now().as_second())
        .fetch_one(&self.pool)
        .await?;
        Ok(active)
    }

    async fn redeem(&self, digest: &ResetTokenDigest, password_hash: &str) -> anyhow::Result<bool> {
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let account: Option<(i64, i64)> = sqlx::query_as(
            "SELECT account_id, credential_version FROM rf_password_reset_tokens WHERE digest = ? AND expires_at > ?",
        )
        .bind(digest.as_bytes().as_slice())
        .bind(Timestamp::now().as_second())
        .fetch_optional(&mut *transaction)
        .await?;
        let Some((account_id, credential_version)) = account else {
            transaction.rollback().await?;
            return Ok(false);
        };
        if !self
            .accounts
            .replace_password(
                &mut transaction,
                account_id,
                credential_version,
                password_hash,
            )
            .await?
        {
            transaction.rollback().await?;
            return Ok(false);
        }

        let consumed = sqlx::query(
            "UPDATE rf_password_reset_tokens SET digest = NULL WHERE digest = ? AND expires_at > ?",
        )
        .bind(digest.as_bytes().as_slice())
        .bind(Timestamp::now().as_second())
        .execute(&mut *transaction)
        .await?;
        if consumed.rows_affected() != 1 {
            transaction.rollback().await?;
            return Ok(false);
        }
        transaction.commit().await?;
        Ok(true)
    }
}
