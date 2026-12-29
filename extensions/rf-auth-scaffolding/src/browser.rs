//! Server-side browser authentication. All SQL is shared by SQLite and PostgreSQL.
//! Only digests of opaque client tokens are retained.
mod notices;

use crate::auth::{AuthError, AuthResult, AuthService};
use crate::AuthConfig;
use async_trait::async_trait;
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::{any::AnyPoolOptions, AnyPool, Row};
use std::sync::Arc;
use time::OffsetDateTime;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Notice {
    VerifyEmail,
    ResetPassword,
}

impl Notice {
    fn category(self) -> &'static str {
        match self {
            Self::VerifyEmail => "verify",
            Self::ResetPassword => "reset",
        }
    }
}

/// Implement this at the application's mail or durable job boundary. Never
/// write the token to a log or an HTTP response.
#[async_trait]
pub trait NotificationSink: Send + Sync {
    async fn send(&self, purpose: Notice, email: &str, token: &str) -> AuthResult<()>;
}

#[cfg(feature = "email")]
#[async_trait]
impl NotificationSink for crate::email::EmailService {
    async fn send(&self, purpose: Notice, email: &str, token: &str) -> AuthResult<()> {
        let mailer = self.clone();
        let (email, token) = (email.to_owned(), token.to_owned());
        tokio::task::spawn_blocking(move || match purpose {
            Notice::VerifyEmail => mailer.send_email_verification(&email, &token),
            Notice::ResetPassword => mailer.send_password_reset(&email, &token),
        })
        .await
        .map_err(|_| AuthError::StoreUnavailable)?
        .map_err(|_| AuthError::StoreUnavailable)
    }
}

/// The only part of the stored account given to downstream HTTP handlers.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct AuthenticatedUser {
    pub id: Uuid,
    pub name: String,
    pub email: String,
    pub email_verified: bool,
}

#[derive(Clone)]
pub(crate) struct BrowserStore {
    pub(crate) pool: AnyPool,
}

pub(crate) struct Account {
    pub user: AuthenticatedUser,
    pub password_hash: String,
    pub generation: String,
    pub sealed_factor: String,
}

pub(crate) fn storage_error(_: sqlx::Error) -> AuthError {
    AuthError::StoreUnavailable
}

pub(crate) fn digest(token: &str) -> String {
    format!("{:x}", Sha256::digest(token.as_bytes()))
}

pub(crate) fn deadline(lifetime: i64) -> AuthResult<i64> {
    if lifetime < 1 {
        return Err(AuthError::InvalidConfiguration);
    }
    OffsetDateTime::now_utc()
        .unix_timestamp()
        .checked_add(lifetime)
        .ok_or(AuthError::InvalidConfiguration)
}

fn identity(row: &sqlx::any::AnyRow) -> AuthResult<AuthenticatedUser> {
    let id: String = row.try_get("id").map_err(storage_error)?;
    Ok(AuthenticatedUser {
        id: id.parse().map_err(|_| AuthError::StoreUnavailable)?,
        name: row.try_get("name").map_err(storage_error)?,
        email: row.try_get("email").map_err(storage_error)?,
        email_verified: row.try_get::<i64, _>("verified").map_err(storage_error)? != 0,
    })
}

impl AuthService {
    /// Connect the HTTP handlers to a dedicated SQLite or PostgreSQL store.
    /// Only creates missing tables. The in-memory SQLite URL is for tests.
    /// Configure one externally visible HTTP(S) origin in AuthConfig::app_url.
    pub async fn connect(config: AuthConfig, database_url: &str) -> AuthResult<Self> {
        if config.enable_two_factor {
            return Err(AuthError::InvalidConfiguration);
        }
        Self::open(config, database_url).await
    }

    /// Allow users to enroll a TOTP authenticator. Requires a dedicated key
    /// shared across replicas and an HTTPS application origin.
    #[cfg(feature = "two-factor")]
    pub async fn connect_with_two_factor(
        config: AuthConfig,
        database_url: &str,
        keys: rf_encryption::KeyRing,
    ) -> AuthResult<Self> {
        if !config.enable_two_factor || !config.app_url.starts_with("https://") {
            return Err(AuthError::InvalidConfiguration);
        }
        let mut service = Self::open(config, database_url).await?;
        service.factor_keys = Some(Arc::new(keys));
        Ok(service)
    }

    async fn open(config: AuthConfig, database_url: &str) -> AuthResult<Self> {
        crate::handlers::origin(&config.app_url)?;
        for lifetime in [
            config.session_lifetime,
            config.remember_lifetime,
            config.password_reset_lifetime,
            config.email_verification_lifetime,
        ] {
            deadline(lifetime)?;
        }
        let sqlite = database_url.starts_with("sqlite:");
        if !sqlite
            && !database_url.starts_with("postgres://")
            && !database_url.starts_with("postgresql://")
        {
            return Err(AuthError::InvalidConfiguration);
        }
        sqlx::any::install_default_drivers();
        let mut options = AnyPoolOptions::new();
        if sqlite {
            // Keep :memory: alive between requests and serialize local writes.
            options = options
                .max_connections(1)
                .min_connections(1)
                .idle_timeout(None)
                .max_lifetime(None);
        }
        let pool = options.connect(database_url).await.map_err(storage_error)?;
        let mut schema = pool.begin().await.map_err(storage_error)?;
        // IF NOT EXISTS alone does not serialize concurrent PostgreSQL
        // catalog inserts by two replicas booting against a fresh database.
        if !sqlite {
            sqlx::query("SELECT pg_advisory_xact_lock(1380336200, 1)")
                .execute(&mut *schema)
                .await
                .map_err(storage_error)?;
        }
        for ddl in [
            "CREATE TABLE IF NOT EXISTS rf_browser_users (
                id TEXT PRIMARY KEY, email TEXT NOT NULL UNIQUE, name TEXT NOT NULL,
                password_hash TEXT NOT NULL, verified BIGINT NOT NULL DEFAULT 0,
                generation TEXT NOT NULL)",
            "CREATE TABLE IF NOT EXISTS rf_browser_sessions (
                digest TEXT PRIMARY KEY, user_id TEXT NOT NULL REFERENCES rf_browser_users(id) ON DELETE CASCADE,
                generation TEXT NOT NULL, expires_at BIGINT NOT NULL)",
            "CREATE INDEX IF NOT EXISTS rf_browser_session_owner ON rf_browser_sessions(user_id)",
            "CREATE INDEX IF NOT EXISTS rf_browser_session_expiry ON rf_browser_sessions(expires_at)",
            "CREATE TABLE IF NOT EXISTS rf_browser_password_confirmations (
                digest TEXT PRIMARY KEY REFERENCES rf_browser_sessions(digest) ON DELETE CASCADE,
                confirmed_at BIGINT NOT NULL)",
            "CREATE TABLE IF NOT EXISTS rf_browser_tokens (
                user_id TEXT NOT NULL REFERENCES rf_browser_users(id) ON DELETE CASCADE,
                purpose TEXT NOT NULL, digest TEXT NOT NULL UNIQUE, expires_at BIGINT NOT NULL,
                PRIMARY KEY(user_id, purpose))",
            "CREATE INDEX IF NOT EXISTS rf_browser_token_expiry ON rf_browser_tokens(expires_at)",
            "CREATE TABLE IF NOT EXISTS rf_browser_notice_jobs (
                request_id TEXT PRIMARY KEY, bucket TEXT UNIQUE NOT NULL, purpose TEXT NOT NULL,
                user_id TEXT REFERENCES rf_browser_users(id) ON DELETE CASCADE, generation TEXT,
                expires_at BIGINT NOT NULL, available_at BIGINT NOT NULL,
                attempts BIGINT NOT NULL DEFAULT 0, lease TEXT NOT NULL DEFAULT '')",
            "CREATE INDEX IF NOT EXISTS rf_browser_jobs_ready ON rf_browser_notice_jobs(available_at,request_id)",
            "CREATE INDEX IF NOT EXISTS rf_browser_jobs_owner ON rf_browser_notice_jobs(user_id)",
            "CREATE TABLE IF NOT EXISTS rf_browser_limits (
                bucket TEXT PRIMARY KEY, attempts BIGINT NOT NULL, expires_at BIGINT NOT NULL)",
            "CREATE INDEX IF NOT EXISTS rf_browser_limit_expiry ON rf_browser_limits(expires_at)",
            "CREATE TABLE IF NOT EXISTS rf_browser_email_changes (
                user_id TEXT PRIMARY KEY REFERENCES rf_browser_users(id) ON DELETE CASCADE, email TEXT NOT NULL,
                generation TEXT NOT NULL, digest TEXT NOT NULL UNIQUE, expires_at BIGINT NOT NULL)",
            "CREATE TABLE IF NOT EXISTS rf_browser_factor_requests (
                user_id TEXT PRIMARY KEY REFERENCES rf_browser_users(id) ON DELETE CASCADE,
                generation TEXT NOT NULL, sealed TEXT NOT NULL, expires_at BIGINT NOT NULL)",
            "CREATE TABLE IF NOT EXISTS rf_browser_login_challenges (
                digest TEXT PRIMARY KEY, user_id TEXT NOT NULL REFERENCES rf_browser_users(id) ON DELETE CASCADE,
                generation TEXT NOT NULL, remember BIGINT NOT NULL, expires_at BIGINT NOT NULL, rehash TEXT, original_hash_digest TEXT)",
            "CREATE INDEX IF NOT EXISTS rf_browser_login_challenges_expiry ON rf_browser_login_challenges(expires_at)",
            "CREATE TABLE IF NOT EXISTS rf_browser_factors (
                user_id TEXT PRIMARY KEY REFERENCES rf_browser_users(id) ON DELETE CASCADE,
                sealed TEXT NOT NULL CHECK (length(sealed) > 0), last_step BIGINT NOT NULL)",
            "CREATE TABLE IF NOT EXISTS rf_browser_recovery (
                user_id TEXT NOT NULL REFERENCES rf_browser_users(id) ON DELETE CASCADE,
                digest TEXT NOT NULL, PRIMARY KEY(user_id, digest))",
        ] {
            sqlx::query(ddl).execute(&mut *schema).await.map_err(storage_error)?;
        }
        schema.commit().await.map_err(storage_error)?;
        let mut service = Self::new(config);
        service.store = Some(BrowserStore { pool });
        Ok(service)
    }

    /// Configure email verification and password recovery delivery.
    pub fn with_notifications(mut self, sink: Arc<dyn NotificationSink>) -> Self {
        self.notifications = Some(sink);
        self
    }

    pub(crate) fn browser(&self) -> AuthResult<&BrowserStore> {
        self.store.as_ref().ok_or(AuthError::StoreUnavailable)
    }

    /// Clear an account's current email verification in the connected store.
    ///
    /// This server-side operation requires the application's authorization.
    /// It invalidates earlier verification links, pending changes to the
    /// address, and queued verification notices, including when the account
    /// was already unverified. It does not send a new link.
    ///
    /// Returns false for a missing account and propagates storage errors.
    /// Sessions retain their identity; routes that require verified addresses
    /// deny the account until it verifies again.
    pub async fn mark_email_as_unverified(&self, account_id: Uuid) -> AuthResult<bool> {
        let mut tx = self.browser()?.pool.begin().await.map_err(storage_error)?;
        let id = account_id.to_string();
        // Lock the user before deleting credentials, matching verification and
        // notice issuance. The next verification must use a newly issued token.
        let updated = sqlx::query("UPDATE rf_browser_users SET verified=0 WHERE id=$1")
            .bind(&id)
            .execute(&mut *tx)
            .await
            .map_err(storage_error)?;
        if updated.rows_affected() == 0 {
            tx.rollback().await.map_err(storage_error)?;
            return Ok(false);
        }
        for statement in [
            "DELETE FROM rf_browser_tokens WHERE user_id=$1 AND purpose='verify'",
            "DELETE FROM rf_browser_email_changes WHERE user_id=$1",
            "DELETE FROM rf_browser_notice_jobs WHERE user_id=$1 AND purpose='verify'",
        ] {
            sqlx::query(statement)
                .bind(&id)
                .execute(&mut *tx)
                .await
                .map_err(storage_error)?;
        }
        tx.commit().await.map_err(storage_error)?;
        Ok(true)
    }

    /// Delete expired credentials. Live lookups also enforce expiry.
    pub async fn prune_expired(&self) -> AuthResult<u64> {
        let mut tx = self.browser()?.pool.begin().await.map_err(storage_error)?;
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let mut count = 0;
        for statement in [
            "DELETE FROM rf_browser_sessions WHERE expires_at <= $1",
            "DELETE FROM rf_browser_login_challenges WHERE expires_at <= $1",
            "DELETE FROM rf_browser_tokens WHERE expires_at <= $1",
            "DELETE FROM rf_browser_limits WHERE expires_at <= $1",
            "DELETE FROM rf_browser_notice_jobs WHERE expires_at <= $1",
            "DELETE FROM rf_browser_factor_requests WHERE expires_at <= $1",
            "DELETE FROM rf_browser_email_changes WHERE expires_at <= $1",
        ] {
            count += sqlx::query(statement)
                .bind(now)
                .execute(&mut *tx)
                .await
                .map_err(storage_error)?
                .rows_affected();
        }
        tx.commit().await.map_err(storage_error)?;
        Ok(count)
    }

    pub(crate) async fn password_task<T: Send + 'static>(
        &self,
        action: impl FnOnce(Self) -> AuthResult<T> + Send + 'static,
    ) -> AuthResult<T> {
        let permit = self
            .hash_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| AuthError::Busy)?;
        let service = self.clone();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            action(service)
        })
        .await
        .map_err(|_| AuthError::StoreUnavailable)?
    }

    pub(crate) async fn issue_notice(&self, email: &str, purpose: Notice) -> AuthResult<()> {
        let mail = self
            .notifications
            .as_ref()
            .ok_or(AuthError::StoreUnavailable)?;
        let store = self.browser()?;
        let token = self.generate_token();
        let expiry = deadline(match purpose {
            Notice::VerifyEmail => self.config.email_verification_lifetime,
            Notice::ResetPassword => self.config.password_reset_lifetime,
        })?;
        let id = digest(&token);
        let mut tx = store.pool.begin().await.map_err(storage_error)?;
        // Keep account-first lock ordering with verification and revocation.
        let owner = sqlx::query_scalar::<_, String>(
            "UPDATE rf_browser_users SET verified=verified
             WHERE email=$1 AND ($2='reset' OR verified=0) RETURNING id",
        )
        .bind(email)
        .bind(purpose.category())
        .fetch_optional(&mut *tx)
        .await
        .map_err(storage_error)?;
        let Some(owner) = owner else {
            tx.rollback().await.map_err(storage_error)?;
            return Ok(());
        };
        sqlx::query(
            "INSERT INTO rf_browser_tokens (user_id, purpose, digest, expires_at)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT(user_id, purpose) DO UPDATE SET digest=excluded.digest, expires_at=excluded.expires_at",
        )
        .bind(owner)
        .bind(purpose.category())
        .bind(&id)
        .bind(expiry)
        .execute(&mut *tx)
        .await
        .map_err(storage_error)?;
        tx.commit().await.map_err(storage_error)?;
        if mail.send(purpose, email, &token).await.is_err() {
            // Do not invalidate a newer token if a concurrent send succeeded.
            sqlx::query("DELETE FROM rf_browser_tokens WHERE digest=$1")
                .bind(&id)
                .execute(&store.pool)
                .await
                .map_err(storage_error)?;
            return Err(AuthError::StoreUnavailable);
        }
        Ok(())
    }
}

impl BrowserStore {
    /// Reserve an attempt before running expensive handlers. The write is
    /// atomic on both backends and does not extend a blocked window.
    pub async fn charge(&self, scope: &str, identity: &str) -> AuthResult<()> {
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let result = sqlx::query(
            "INSERT INTO rf_browser_limits (bucket, attempts, expires_at) VALUES ($1, 1, $2)
             ON CONFLICT(bucket) DO UPDATE SET
               attempts=CASE WHEN rf_browser_limits.expires_at <= $3 THEN 1 ELSE rf_browser_limits.attempts+1 END,
               expires_at=CASE WHEN rf_browser_limits.expires_at <= $3 THEN excluded.expires_at ELSE rf_browser_limits.expires_at END
             WHERE rf_browser_limits.attempts < 5 OR rf_browser_limits.expires_at <= $3"
        ).bind(digest(&format!("{scope}\0{identity}"))).bind(now+60).bind(now)
            .execute(&self.pool).await.map_err(storage_error)?;
        if result.rows_affected() == 0 {
            return Err(AuthError::RateLimited);
        }
        Ok(())
    }

    pub async fn clear_attempts(&self, scope: &str, identity: &str) -> AuthResult<()> {
        sqlx::query("DELETE FROM rf_browser_limits WHERE bucket=$1")
            .bind(digest(&format!("{scope}\0{identity}")))
            .execute(&self.pool)
            .await
            .map_err(storage_error)?;
        Ok(())
    }

    pub async fn create(&self, name: String, email: &str, hash: String) -> AuthResult<()> {
        let result = sqlx::query(
            "INSERT INTO rf_browser_users (id, name, email, password_hash, generation)
             VALUES ($1, $2, $3, $4, $5) ON CONFLICT(email) DO NOTHING",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(name)
        .bind(email)
        .bind(hash)
        .bind(Uuid::new_v4().to_string())
        .execute(&self.pool)
        .await
        .map_err(storage_error)?;
        if result.rows_affected() == 0 {
            return Err(AuthError::EmailAlreadyExists);
        }
        Ok(())
    }

    pub async fn account(&self, email: &str) -> AuthResult<Option<Account>> {
        let row = sqlx::query(
            "SELECT u.id, u.name, u.email, u.verified, u.password_hash, u.generation,
        COALESCE(f.sealed, '') AS sealed_factor FROM rf_browser_users u
        LEFT JOIN rf_browser_factors f ON f.user_id=u.id WHERE u.email=$1",
        )
        .bind(email)
        .fetch_optional(&self.pool)
        .await
        .map_err(storage_error)?;
        row.as_ref()
            .map(|row| {
                Ok(Account {
                    user: identity(row)?,
                    password_hash: row.try_get("password_hash").map_err(storage_error)?,
                    generation: row.try_get("generation").map_err(storage_error)?,
                    sealed_factor: row.try_get("sealed_factor").map_err(storage_error)?,
                })
            })
            .transpose()
    }

    #[cfg(feature = "two-factor")]
    pub(crate) async fn issue_login_challenge(
        &self,
        account: &Account,
        token: &str,
        remember: bool,
        rehash: Option<&str>,
    ) -> AuthResult<()> {
        sqlx::query(
            "INSERT INTO rf_browser_login_challenges (digest,user_id,generation,remember,expires_at,rehash,original_hash_digest)
             VALUES ($1,$2,$3,$4,$5,$6,$7)",
        )
        .bind(digest(token)).bind(account.user.id.to_string()).bind(&account.generation)
        .bind(i64::from(remember)).bind(deadline(300)?).bind(rehash)
        .bind(rehash.map(|_| digest(&account.password_hash)))
        .execute(&self.pool).await.map_err(storage_error)?;
        Ok(())
    }

    pub(crate) async fn lookup_login_challenge(
        &self,
        token: &str,
    ) -> AuthResult<(Account, bool, Option<String>)> {
        let (email, remember, generation, rehash, original_hash_digest): (String, i64, String, Option<String>, Option<String>) =
            sqlx::query_as(
                "SELECT u.email,c.remember,c.generation,c.rehash,c.original_hash_digest FROM rf_browser_login_challenges c
             JOIN rf_browser_users u ON u.id=c.user_id AND u.generation=c.generation
             WHERE c.digest=$1 AND c.expires_at>$2",
            )
            .bind(digest(token))
            .bind(OffsetDateTime::now_utc().unix_timestamp())
            .fetch_optional(&self.pool)
            .await
            .map_err(storage_error)?
            .ok_or(AuthError::InvalidToken)?;
        let account = self
            .account(&email)
            .await?
            .filter(|account| account.generation == generation)
            .ok_or(AuthError::InvalidToken)?;
        let rehash =
            rehash.filter(|_| original_hash_digest == Some(digest(&account.password_hash)));
        Ok((account, remember != 0, rehash))
    }

    pub(crate) async fn revoke_login_challenge(&self, token: &str) -> AuthResult<()> {
        sqlx::query("DELETE FROM rf_browser_login_challenges WHERE digest=$1")
            .bind(digest(token))
            .execute(&self.pool)
            .await
            .map_err(storage_error)?;
        Ok(())
    }

    pub async fn rotate(
        &self,
        account: &Account,
        previous: Option<&str>,
        next: &str,
        ttl: i64,
        rehash: Option<&str>,
        challenge: Option<&str>,
    ) -> AuthResult<()> {
        let mut tx = self.pool.begin().await.map_err(storage_error)?;
        let locked = sqlx::query(
            "UPDATE rf_browser_users SET password_hash=COALESCE($1, password_hash)
             WHERE id=$2 AND generation=$3 AND password_hash=$4",
        )
        .bind(rehash)
        .bind(account.user.id.to_string())
        .bind(&account.generation)
        .bind(&account.password_hash)
        .execute(&mut *tx)
        .await
        .map_err(storage_error)?;
        if locked.rows_affected() != 1 {
            return Err(AuthError::InvalidCredentials);
        }
        if let Some(challenge) = challenge {
            let redeemed = sqlx::query(
                "DELETE FROM rf_browser_login_challenges WHERE digest=$1 AND user_id=$2
                    AND generation=$3 AND expires_at>$4",
            )
            .bind(digest(challenge))
            .bind(account.user.id.to_string())
            .bind(&account.generation)
            .bind(OffsetDateTime::now_utc().unix_timestamp())
            .execute(&mut *tx)
            .await
            .map_err(storage_error)?;
            if redeemed.rows_affected() != 1 {
                return Err(AuthError::InvalidToken);
            }
        }
        if let Some(previous) = previous {
            sqlx::query("DELETE FROM rf_browser_sessions WHERE digest=$1")
                .bind(digest(previous))
                .execute(&mut *tx)
                .await
                .map_err(storage_error)?;
        }
        let result = sqlx::query(
            "INSERT INTO rf_browser_sessions (digest, user_id, generation, expires_at)
             SELECT $1, id, generation, $2 FROM rf_browser_users WHERE id=$3 AND generation=$4",
        )
        .bind(digest(next))
        .bind(deadline(ttl)?)
        .bind(account.user.id.to_string())
        .bind(&account.generation)
        .execute(&mut *tx)
        .await
        .map_err(storage_error)?;
        if result.rows_affected() == 0 {
            return Err(AuthError::InvalidCredentials);
        }
        tx.commit().await.map_err(storage_error)?;
        Ok(())
    }

    pub(crate) async fn password_confirmation(
        &self,
        token: &str,
        user: &AuthenticatedUser,
        lifetime: i64,
    ) -> AuthResult<bool> {
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let cutoff = now.saturating_sub(lifetime);
        let recent: Option<i64> = sqlx::query_scalar(
            "SELECT c.confirmed_at FROM rf_browser_password_confirmations c
             JOIN rf_browser_sessions s ON s.digest=c.digest
             JOIN rf_browser_users u ON u.id=s.user_id AND u.generation=s.generation
             WHERE s.digest=$1 AND s.user_id=$2 AND s.expires_at>$3
             AND c.confirmed_at>$4 AND c.confirmed_at<=$3",
        )
        .bind(digest(token))
        .bind(user.id.to_string())
        .bind(now)
        .bind(cutoff)
        .fetch_optional(&self.pool)
        .await
        .map_err(storage_error)?;
        Ok(recent.is_some())
    }

    pub async fn resolve(&self, token: &str) -> AuthResult<Option<AuthenticatedUser>> {
        let row = sqlx::query(
            "SELECT u.id, u.name, u.email, u.verified FROM rf_browser_users u
             JOIN rf_browser_sessions s ON u.id=s.user_id AND u.generation=s.generation
             WHERE s.digest=$1 AND s.expires_at > $2",
        )
        .bind(digest(token))
        .bind(OffsetDateTime::now_utc().unix_timestamp())
        .fetch_optional(&self.pool)
        .await
        .map_err(storage_error)?;
        row.as_ref().map(identity).transpose()
    }

    pub async fn revoke(&self, token: &str) -> AuthResult<()> {
        sqlx::query("DELETE FROM rf_browser_sessions WHERE digest=$1")
            .bind(digest(token))
            .execute(&self.pool)
            .await
            .map_err(storage_error)?;
        Ok(())
    }

    pub async fn verify(&self, token: &str) -> AuthResult<()> {
        let mut tx = self.pool.begin().await.map_err(storage_error)?;
        let key = digest(token);
        let id=sqlx::query_scalar::<_,String>("UPDATE rf_browser_users SET verified=1
            WHERE verified=0 AND id=(SELECT user_id FROM rf_browser_tokens WHERE purpose='verify' AND digest=$1 AND expires_at>$2)
            RETURNING id")
            .bind(&key).bind(OffsetDateTime::now_utc().unix_timestamp()).fetch_optional(&mut *tx).await.map_err(storage_error)?;
        if let Some(id) = id {
            let count = sqlx::query(
                "DELETE FROM rf_browser_tokens WHERE user_id=$1 AND purpose='verify'
                AND digest=$2 AND expires_at>$3",
            )
            .bind(id)
            .bind(&key)
            .bind(OffsetDateTime::now_utc().unix_timestamp())
            .execute(&mut *tx)
            .await
            .map_err(storage_error)?
            .rows_affected();
            if count != 1 {
                return Err(AuthError::InvalidToken);
            }
        } else {
            // Keep the old address until the new mailbox proves ownership.
            let id=sqlx::query_scalar::<_,String>("UPDATE rf_browser_users
                SET email=(SELECT email FROM rf_browser_email_changes WHERE digest=$1), verified=1, generation=$2
                WHERE id=(SELECT user_id FROM rf_browser_email_changes
                    WHERE digest=$1 AND expires_at>$3 AND generation=rf_browser_users.generation)
                RETURNING id")
                .bind(&key).bind(Uuid::new_v4().to_string()).bind(OffsetDateTime::now_utc().unix_timestamp())
                .fetch_optional(&mut *tx).await.map_err(|error|{
                    if error.as_database_error().is_some_and(|err|err.is_unique_violation()) {
                        AuthError::EmailAlreadyExists
                    }else{storage_error(error)}
                })?.ok_or(AuthError::InvalidToken)?;
            let count=sqlx::query("DELETE FROM rf_browser_email_changes WHERE user_id=$1 AND digest=$2 AND expires_at>$3")
                .bind(&id).bind(key).bind(OffsetDateTime::now_utc().unix_timestamp()).execute(&mut *tx).await.map_err(storage_error)?.rows_affected();
            if count != 1 {
                return Err(AuthError::InvalidToken);
            }
            Self::revoke_credentials(&mut tx, &id).await?;
        }
        tx.commit().await.map_err(storage_error)
    }

    pub async fn reset(&self, email: &str, token: &str, hash: String) -> AuthResult<()> {
        let mut tx = self.pool.begin().await.map_err(storage_error)?;
        let key = digest(token);
        // Lock the account first, in the same order as profile writes. Check
        // single-use and expiry again after waiting for a concurrent writer.
        let id = sqlx::query_scalar::<_, String>(
            "UPDATE rf_browser_users SET password_hash=$1, generation=$2
            WHERE email=$3 AND id=(SELECT user_id FROM rf_browser_tokens WHERE purpose='reset'
            AND digest=$4 AND expires_at>$5) RETURNING id",
        )
        .bind(hash)
        .bind(Uuid::new_v4().to_string())
        .bind(email)
        .bind(&key)
        .bind(OffsetDateTime::now_utc().unix_timestamp())
        .fetch_optional(&mut *tx)
        .await
        .map_err(storage_error)?
        .ok_or(AuthError::InvalidToken)?;
        let count = sqlx::query(
            "DELETE FROM rf_browser_tokens WHERE user_id=$1 AND digest=$2
            AND purpose='reset' AND expires_at>$3",
        )
        .bind(&id)
        .bind(&key)
        .bind(OffsetDateTime::now_utc().unix_timestamp())
        .execute(&mut *tx)
        .await
        .map_err(storage_error)?
        .rows_affected();
        if count != 1 {
            return Err(AuthError::InvalidToken);
        }
        Self::revoke_credentials(&mut tx, &id).await?;
        tx.commit().await.map_err(storage_error)
    }

    pub async fn revoke_credentials(
        tx: &mut sqlx::Transaction<'_, sqlx::Any>,
        id: &str,
    ) -> AuthResult<()> {
        for statement in [
            "DELETE FROM rf_browser_sessions WHERE user_id=$1",
            "DELETE FROM rf_browser_email_changes WHERE user_id=$1",
            "DELETE FROM rf_browser_factor_requests WHERE user_id=$1",
            "DELETE FROM rf_browser_tokens WHERE user_id=$1 AND purpose='reset'",
        ] {
            sqlx::query(statement)
                .bind(id)
                .execute(&mut **tx)
                .await
                .map_err(storage_error)?;
        }
        Ok(())
    }
}
