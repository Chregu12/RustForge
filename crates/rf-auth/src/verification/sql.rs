use async_trait::async_trait;
use sqlx::{Database, Pool};

use super::{EmailVerificationAccount, EmailVerificationAttempt, EmailVerificationStore};

/// Integrate the application's account schema with the verification store.
#[async_trait]
pub trait SqlEmailVerificationAccounts<DB: Database>: Send + Sync + 'static {
    /// Read an eligible, unverified account's current address and revision by ID.
    async fn pending_account(
        &self,
        connection: &mut DB::Connection,
        account_id: i64,
    ) -> sqlx::Result<Option<EmailVerificationAccount>>;

    /// Perform a conditional update on the supplied connection. Match the
    /// account ID, exact stored address, revision, eligibility, and unverified
    /// status in the UPDATE predicate and report whether it changed a row. Use
    /// the application's byte-exact comparison when the column has a
    /// case-insensitive collation. Run this UPDATE before any reads in the
    /// transaction to avoid upgrading a SQLite read transaction to a write.
    /// The store rolls back on error, expiry, or a false result.
    async fn mark_verified(
        &self,
        connection: &mut DB::Connection,
        attempt: &EmailVerificationAttempt,
    ) -> sqlx::Result<bool>;
}

/// Opt in to clearing an account's persisted email verification.
#[async_trait]
pub trait SqlEmailVerificationRevocation<DB: Database>: SqlEmailVerificationAccounts<DB> {
    /// Set the account's verification flag to false (or its timestamp to NULL)
    /// and advance the same revision checked by the verification callback.
    /// Perform both changes in one conditional write on the supplied connection.
    ///
    /// Return true if the account was updated, even when it was already
    /// unverified. Return false for missing or ineligible accounts. An old
    /// revision must never be reused. An error or false result rolls back.
    async fn mark_unverified(
        &self,
        connection: &mut DB::Connection,
        account_id: i64,
    ) -> sqlx::Result<bool>;
}

/// Uses the existing account pool and table to persist verification on SQLite
/// or PostgreSQL. The application owns its account schema and migrations.
///
/// For a table with a boolean `verified` column, the account callback can use
/// an update of this form. Adapt the address comparison to the table's collation
/// and add the application's eligibility predicate.
///
/// ```sql
/// UPDATE accounts SET verified = TRUE
/// WHERE id = $1 AND email = $2 AND email_revision = $3 AND NOT verified
/// ```
///
/// Every address change and explicit revocation must advance the revision and
/// clear the verified flag in the same update. Pass this store to
/// [`super::persistent_email_verification_routes`] and issue fresh links when
/// moving to the account-backed routes.
pub struct SqlEmailVerificationStore<DB: Database, A> {
    pool: Pool<DB>,
    accounts: A,
}

impl<DB: Database, A: SqlEmailVerificationAccounts<DB>> SqlEmailVerificationStore<DB, A> {
    pub fn new(pool: Pool<DB>, accounts: A) -> Self {
        Self { pool, accounts }
    }
}

impl<DB: Database, A: SqlEmailVerificationRevocation<DB>> SqlEmailVerificationStore<DB, A> {
    /// Mark the account's current address unverified and invalidate old links.
    ///
    /// Call this from an authorized account-management operation. The method
    /// has no HTTP endpoint and does not send mail. A new verification link
    /// must be issued after each successful call.
    ///
    /// An adapter for the example schema can use
    /// `UPDATE accounts SET verified = FALSE, email_revision = email_revision + 1 WHERE id = $1`,
    /// with any required eligibility predicate. The method returns false for
    /// a missing or ineligible account and propagates database errors.
    pub async fn mark_email_as_unverified(&self, account_id: i64) -> sqlx::Result<bool> {
        let mut transaction = self.pool.begin().await?;
        let changed = self
            .accounts
            .mark_unverified(&mut transaction, account_id)
            .await?;
        if changed {
            transaction.commit().await?;
        } else {
            transaction.rollback().await?;
        }
        Ok(changed)
    }
}

#[async_trait]
impl<DB: Database, A: SqlEmailVerificationAccounts<DB>> EmailVerificationStore
    for SqlEmailVerificationStore<DB, A>
{
    async fn pending_account(
        &self,
        account_id: i64,
    ) -> anyhow::Result<Option<EmailVerificationAccount>> {
        let mut connection = self.pool.acquire().await?;
        Ok(self
            .accounts
            .pending_account(&mut connection, account_id)
            .await?)
    }

    async fn confirm(&self, attempt: &EmailVerificationAttempt) -> anyhow::Result<bool> {
        if attempt.is_expired() {
            return Ok(false);
        }
        let mut transaction = self.pool.begin().await?;
        let marked = self
            .accounts
            .mark_verified(&mut transaction, attempt)
            .await?;
        if marked && !attempt.is_expired() {
            transaction.commit().await?;
            Ok(true)
        } else {
            transaction.rollback().await?;
            Ok(false)
        }
    }
}
