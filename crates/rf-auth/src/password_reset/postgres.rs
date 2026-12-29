use async_trait::async_trait;
use sqlx::{PgConnection, PgPool};
use std::time::Duration;

use super::{PasswordResetStore, ResetAccount, ResetTokenDigest};

const BEGIN_TRANSACTION: &str = "BEGIN ISOLATION LEVEL READ COMMITTED";

/// Connect an application's account schema to the PostgreSQL password reset store.
#[async_trait]
pub trait PostgresPasswordResetAccounts: Send + Sync + 'static {
    /// Resolve an eligible account by email using the supplied connection. Use
    /// the application's normal canonicalization and return the stored address.
    /// Use a read-only query without row locks. Redemption locks the token
    /// before updating the account, so taking an account lock here could deadlock.
    async fn find_reset_account(
        &self,
        connection: &mut PgConnection,
        email: &str,
    ) -> sqlx::Result<Option<ResetAccount>>;

    /// Update the password and advance the credential revision only if the
    /// account remains eligible and the revision matches. Use the supplied
    /// connection for all changes, including any session revocation. Return
    /// `false` when the account changed or is ineligible. The store rolls back
    /// the transaction on `false` or error.
    async fn replace_password(
        &self,
        connection: &mut PgConnection,
        account_id: i64,
        credential_version: i64,
        password_hash: &str,
    ) -> sqlx::Result<bool>;
}

/// Stores one reset token digest per account in the PostgreSQL account database.
pub struct PostgresPasswordResetStore<A> {
    pool: PgPool,
    accounts: A,
}

impl<A: PostgresPasswordResetAccounts> PostgresPasswordResetStore<A> {
    /// Ensure the reset token table exists in the account database. Use a pool
    /// with a consistent search path and permission to create the table and index.
    pub async fn new(pool: PgPool, accounts: A) -> sqlx::Result<Self> {
        let mut transaction = pool.begin_with(BEGIN_TRANSACTION).await?;
        // PostgreSQL can race on the catalog entries for concurrent CREATE TABLE
        // IF NOT EXISTS calls. Serialize initialization across app replicas.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext('rf_password_reset_tokens'))")
            .execute(&mut *transaction)
            .await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS rf_password_reset_tokens (
                account_id BIGINT PRIMARY KEY,
                credential_version BIGINT NOT NULL,
                digest BYTEA UNIQUE CHECK (digest IS NULL OR octet_length(digest) = 32),
                issued_at TIMESTAMPTZ NOT NULL,
                expires_at TIMESTAMPTZ NOT NULL
            )",
        )
        .execute(&mut *transaction)
        .await?;
        sqlx::query(
            "CREATE INDEX IF NOT EXISTS rf_password_reset_tokens_expires_at_idx
             ON rf_password_reset_tokens (expires_at)",
        )
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(Self { pool, accounts })
    }

    /// Delete expired rows. The application can call this from scheduled maintenance.
    pub async fn prune_expired(&self) -> sqlx::Result<u64> {
        let result = sqlx::query(
            "DELETE FROM rf_password_reset_tokens WHERE expires_at <= statement_timestamp()",
        )
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected())
    }
}

#[async_trait]
impl<A: PostgresPasswordResetAccounts> PasswordResetStore for PostgresPasswordResetStore<A> {
    async fn issue(
        &self,
        email: &str,
        digest: &ResetTokenDigest,
        lifetime: Duration,
        minimum_interval: Duration,
    ) -> anyhow::Result<Option<String>> {
        anyhow::ensure!(
            lifetime >= minimum_interval && !minimum_interval.is_zero(),
            "reset lifetime must cover the throttle interval"
        );
        let mut transaction = self.pool.begin_with(BEGIN_TRANSACTION).await?;
        let Some(account) = self
            .accounts
            .find_reset_account(&mut transaction, email)
            .await?
        else {
            transaction.rollback().await?;
            return Ok(None);
        };

        let result = sqlx::query(
            "INSERT INTO rf_password_reset_tokens (account_id, credential_version, digest, issued_at, expires_at)
             VALUES ($1, $2, $3, statement_timestamp(), statement_timestamp() + $4::interval)
             ON CONFLICT (account_id) DO UPDATE SET
                credential_version = EXCLUDED.credential_version,
                digest = EXCLUDED.digest,
                issued_at = EXCLUDED.issued_at,
                expires_at = EXCLUDED.expires_at
             WHERE rf_password_reset_tokens.issued_at <= EXCLUDED.issued_at - $5::interval",
        )
        .bind(account.id)
        .bind(account.credential_version)
        .bind(digest.as_bytes().as_slice())
        .bind(lifetime)
        .bind(minimum_interval)
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok((result.rows_affected() == 1).then_some(account.email))
    }

    async fn is_active(&self, digest: &ResetTokenDigest) -> anyhow::Result<bool> {
        let active = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM rf_password_reset_tokens
                           WHERE digest = $1 AND expires_at > statement_timestamp())",
        )
        .bind(digest.as_bytes().as_slice())
        .fetch_one(&self.pool)
        .await?;
        Ok(active)
    }

    async fn redeem(&self, digest: &ResetTokenDigest, password_hash: &str) -> anyhow::Result<bool> {
        let mut transaction = self.pool.begin_with(BEGIN_TRANSACTION).await?;
        let account: Option<(i64, i64)> = sqlx::query_as(
            "SELECT account_id, credential_version FROM rf_password_reset_tokens
             WHERE digest = $1 AND expires_at > clock_timestamp()
             FOR UPDATE",
        )
        .bind(digest.as_bytes().as_slice())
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

        // Recheck expiry against the database clock after the account update.
        let consumed = sqlx::query(
            "UPDATE rf_password_reset_tokens SET digest = NULL
             WHERE digest = $1 AND expires_at > clock_timestamp()",
        )
        .bind(digest.as_bytes().as_slice())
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
