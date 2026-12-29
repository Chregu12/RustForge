//! One-time, tenant-scoped links between authenticated platform and app accounts.

use std::time::Duration;

use sha2::{Digest, Sha256};
use sqlx::{Sqlite, Transaction};
use uuid::Uuid;

use super::{BindingKey, Capability, Converse, ConverseError, GitHubIdentity, Principal};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedAccount {
    pub account_tenant: String,
    pub account_id: String,
}

pub(super) async fn initialize(
    transaction: &mut Transaction<'_, Sqlite>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS rf_converse_link_codes (
            code_hash BLOB PRIMARY KEY, bot TEXT NOT NULL, connection TEXT NOT NULL,
            platform_tenant TEXT NOT NULL, account_tenant TEXT NOT NULL,
            account_id TEXT NOT NULL, expires_at INTEGER NOT NULL
        )",
    )
    .execute(&mut **transaction)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS rf_converse_link_code_expiry
         ON rf_converse_link_codes(expires_at)",
    )
    .execute(&mut **transaction)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS rf_converse_link_code_owner ON rf_converse_link_codes
         (bot,connection,platform_tenant,account_tenant,account_id)",
    )
    .execute(&mut **transaction)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS rf_converse_linked_accounts (
            bot TEXT NOT NULL, connection TEXT NOT NULL, platform_tenant TEXT NOT NULL,
            platform_owner TEXT NOT NULL, account_tenant TEXT NOT NULL, account_id TEXT NOT NULL,
            PRIMARY KEY (bot,connection,platform_tenant,platform_owner)
        )",
    )
    .execute(&mut **transaction)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS rf_converse_github_states (
            digest BLOB PRIMARY KEY, bot TEXT NOT NULL, connection TEXT NOT NULL,
            repository TEXT NOT NULL, account_tenant TEXT NOT NULL, account_id TEXT NOT NULL,
            client_id TEXT NOT NULL, callback TEXT NOT NULL, verifier TEXT NOT NULL,
            expires_at INTEGER NOT NULL
        )",
    )
    .execute(&mut **transaction)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS rf_converse_github_states_expiry
         ON rf_converse_github_states(expires_at)",
    )
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

fn valid_identifier(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= 512
}

fn hash(code: &str) -> Vec<u8> {
    Sha256::digest(code.as_bytes()).to_vec()
}

/// Recognize plausible link codes before any model or transcript sees the message.
pub(super) fn link_code(text: &str) -> Option<&str> {
    let text = text.trim();
    let code = text.strip_prefix("/start ").unwrap_or(text).trim();
    let suffix = code.strip_prefix("link-")?;
    (suffix.len() == 32 && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())).then_some(code)
}

impl Converse {
    /// Enable issue and redemption of platform account link codes.
    pub fn with_account_linking(mut self) -> Self {
        self.account_linking = true;
        self
    }

    /// Generate a single-use link code for an already authenticated application user.
    /// Deliver it privately to that user. Issuing another code replaces the old code
    /// for the same bot, connection, workspace and application account.
    pub async fn issue_link_code(
        &self,
        bot: &str,
        connection: &str,
        platform_tenant: &str,
        account: &LinkedAccount,
        ttl: Duration,
    ) -> Result<String, ConverseError> {
        if !self.supports(bot, connection, Capability::PrivateAccountLink)? {
            return Err(ConverseError::Configuration);
        }
        self.validate_link(
            bot,
            connection,
            platform_tenant,
            &account.account_tenant,
            &account.account_id,
        )?;
        let ttl = i64::try_from(ttl.as_secs())
            .ok()
            .filter(|seconds| (1..=900).contains(seconds))
            .ok_or(ConverseError::Configuration)?;
        let code = format!("link-{}", Uuid::new_v4().simple());
        let mut transaction = self.store.pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query("DELETE FROM rf_converse_link_codes WHERE expires_at<=unixepoch()")
            .execute(&mut *transaction)
            .await?;
        sqlx::query(
            "DELETE FROM rf_converse_link_codes
             WHERE bot=? AND connection=? AND platform_tenant=? AND account_tenant=? AND account_id=?",
        ).bind(bot).bind(connection).bind(platform_tenant).bind(&account.account_tenant).bind(&account.account_id)
            .execute(&mut *transaction).await?;
        sqlx::query(
            "INSERT INTO rf_converse_link_codes
             (code_hash,bot,connection,platform_tenant,account_tenant,account_id,expires_at)
             VALUES (?,?,?,?,?,?,unixepoch()+?)",
        )
        .bind(hash(&code))
        .bind(bot)
        .bind(connection)
        .bind(platform_tenant)
        .bind(&account.account_tenant)
        .bind(&account.account_id)
        .bind(ttl)
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(code)
    }

    /// Read an application account for an already authenticated platform identity.
    pub async fn linked_account(
        &self,
        bot: &str,
        connection: &str,
        platform: &Principal,
    ) -> Result<Option<LinkedAccount>, ConverseError> {
        self.validate_link(
            bot,
            connection,
            &platform.tenant,
            &platform.owner,
            &platform.owner,
        )?;
        let account: Option<(String, String)> = sqlx::query_as(
            "SELECT account_tenant,account_id FROM rf_converse_linked_accounts
             WHERE bot=? AND connection=? AND platform_tenant=? AND platform_owner=?",
        )
        .bind(bot)
        .bind(connection)
        .bind(&platform.tenant)
        .bind(&platform.owner)
        .fetch_optional(&self.store.pool)
        .await?;
        Ok(account.map(|(account_tenant, account_id)| LinkedAccount {
            account_tenant,
            account_id,
        }))
    }

    /// Remove a link owned by the supplied, authenticated application account.
    pub async fn unlink_account(
        &self,
        bot: &str,
        connection: &str,
        platform: &Principal,
        account: &LinkedAccount,
    ) -> Result<bool, ConverseError> {
        self.validate_link(
            bot,
            connection,
            &platform.tenant,
            &account.account_tenant,
            &account.account_id,
        )?;
        if !valid_identifier(&platform.owner) {
            return Err(ConverseError::Configuration);
        }
        Ok(sqlx::query(
            "DELETE FROM rf_converse_linked_accounts
             WHERE bot=? AND connection=? AND platform_tenant=? AND platform_owner=?
                AND account_tenant=? AND account_id=?",
        )
        .bind(bot)
        .bind(connection)
        .bind(&platform.tenant)
        .bind(&platform.owner)
        .bind(&account.account_tenant)
        .bind(&account.account_id)
        .execute(&self.store.pool)
        .await?
        .rows_affected()
            != 0)
    }

    /// Start a GitHub link for the currently authenticated application account.
    /// The application redirects that same signed-in browser to the returned URL.
    pub async fn begin_github_link(
        &self,
        bot: &str,
        connection: &str,
        account: &LinkedAccount,
        github: &GitHubIdentity,
    ) -> Result<reqwest::Url, ConverseError> {
        if !self.supports(bot, connection, Capability::OAuthAccountLink)? {
            return Err(ConverseError::Configuration);
        }
        self.validate_link(
            bot,
            connection,
            &github.repository,
            &account.account_tenant,
            &account.account_id,
        )?;
        let state = random_token();
        let verifier = random_token();
        let url = github
            .authorization_url(&state, &verifier)
            .map_err(|_| ConverseError::AccountVerification)?;
        let mut tx = self.store.pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query("DELETE FROM rf_converse_github_states WHERE expires_at<=unixepoch()")
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO rf_converse_github_states
             (digest,bot,connection,repository,account_tenant,account_id,client_id,callback,verifier,expires_at)
             VALUES (?,?,?,?,?,?,?,?,?,unixepoch()+600)",
        ).bind(hash(&state)).bind(bot).bind(connection).bind(&github.repository)
            .bind(&account.account_tenant).bind(&account.account_id).bind(&github.client_id)
            .bind(github.redirect_uri.as_str()).bind(verifier).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(url)
    }

    /// Complete the callback. The application authenticates its local session
    /// again and supplies the same account used to start the link.
    pub async fn complete_github_link(
        &self,
        bot: &str,
        connection: &str,
        account: &LinkedAccount,
        github: &GitHubIdentity,
        state: &str,
        code: &str,
    ) -> Result<Principal, ConverseError> {
        if !self.supports(bot, connection, Capability::OAuthAccountLink)? {
            return Err(ConverseError::Configuration);
        }
        self.validate_link(
            bot,
            connection,
            &github.repository,
            &account.account_tenant,
            &account.account_id,
        )?;
        if state.len() != 64
            || !state.bytes().all(|byte| byte.is_ascii_hexdigit())
            || code.is_empty()
            || code.len() > 512
        {
            return Err(ConverseError::AccountVerification);
        }
        let verifier: String = sqlx::query_scalar(
            "DELETE FROM rf_converse_github_states
             WHERE digest=? AND bot=? AND connection=? AND repository=? AND account_tenant=?
               AND account_id=? AND client_id=? AND callback=? AND expires_at>unixepoch()
             RETURNING verifier",
        )
        .bind(hash(state))
        .bind(bot)
        .bind(connection)
        .bind(&github.repository)
        .bind(&account.account_tenant)
        .bind(&account.account_id)
        .bind(&github.client_id)
        .bind(github.redirect_uri.as_str())
        .fetch_optional(&self.store.pool)
        .await?
        .ok_or(ConverseError::AccountVerification)?;
        let id = github
            .identify(code, &verifier)
            .await
            .map_err(|_| ConverseError::AccountVerification)?;
        let platform = Principal::new(&github.repository, id.to_string());
        let mut tx = self.store.pool.begin_with("BEGIN IMMEDIATE").await?;
        let result = sqlx::query(
            "INSERT INTO rf_converse_linked_accounts
             (bot,connection,platform_tenant,platform_owner,account_tenant,account_id)
             VALUES (?,?,?,?,?,?) ON CONFLICT (bot,connection,platform_tenant,platform_owner)
             DO UPDATE SET account_id=excluded.account_id
             WHERE rf_converse_linked_accounts.account_tenant=excluded.account_tenant
               AND rf_converse_linked_accounts.account_id=excluded.account_id",
        )
        .bind(bot)
        .bind(connection)
        .bind(&platform.tenant)
        .bind(&platform.owner)
        .bind(&account.account_tenant)
        .bind(&account.account_id)
        .execute(&mut *tx)
        .await?;
        if result.rows_affected() == 0 {
            return Err(ConverseError::AccountAlreadyLinked);
        }
        tx.commit().await?;
        Ok(platform)
    }

    fn validate_link(
        &self,
        bot: &str,
        connection: &str,
        platform_tenant: &str,
        owner_tenant: &str,
        owner: &str,
    ) -> Result<(), ConverseError> {
        if !self.account_linking
            || !self.bindings.contains_key(&(bot.into(), connection.into()))
            || ![platform_tenant, owner_tenant, owner]
                .into_iter()
                .all(valid_identifier)
        {
            return Err(ConverseError::Configuration);
        }
        Ok(())
    }

    pub(super) async fn redeem_link(
        &self,
        route: &BindingKey,
        platform: &Principal,
        code: &str,
        private: bool,
    ) -> Result<bool, ConverseError> {
        if !self.account_linking {
            return Ok(false);
        }
        self.validate_link(
            &route.0,
            &route.1,
            &platform.tenant,
            &platform.owner,
            &platform.owner,
        )?;
        if link_code(code) != Some(code) {
            return Ok(false);
        }
        let mut transaction = self.store.pool.begin_with("BEGIN IMMEDIATE").await?;
        let account: Option<(String, String)> = sqlx::query_as(
            "DELETE FROM rf_converse_link_codes
             WHERE code_hash=? AND bot=? AND connection=? AND platform_tenant=?
                 AND expires_at>unixepoch() RETURNING account_tenant,account_id",
        )
        .bind(hash(code))
        .bind(&route.0)
        .bind(&route.1)
        .bind(&platform.tenant)
        .fetch_optional(&mut *transaction)
        .await?;
        let linked = if let Some((account_tenant, account_id)) = account.filter(|_| private) {
            sqlx::query(
                "INSERT INTO rf_converse_linked_accounts
                 (bot,connection,platform_tenant,platform_owner,account_tenant,account_id)
                 VALUES (?,?,?,?,?,?) ON CONFLICT DO NOTHING",
            )
            .bind(&route.0)
            .bind(&route.1)
            .bind(&platform.tenant)
            .bind(&platform.owner)
            .bind(account_tenant)
            .bind(account_id)
            .execute(&mut *transaction)
            .await?
            .rows_affected()
                != 0
        } else {
            false
        };
        transaction.commit().await?;
        Ok(linked)
    }
}

fn random_token() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}
