//! Shared asynchronous storage for Socialite browser flows and linked accounts.

mod accounts;

use crate::{
    routes::{
        check_local_user, complete_browser_flow, exchange_callback, invalid_callback,
        prepare_redirect, CallbackOutcome, CallbackParams,
    },
    state::{BrowserFlow, FlowPurpose, SessionBinding},
    Driver, SocialiteError, SocialiteManager,
};
use rf_encryption::KeyRing;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::{sync::Arc, time::Duration};

/// PostgreSQL migration for the browser-flow and social-account tables.
pub const POSTGRES_SCHEMA_SQL: &str = include_str!("../../migrations/postgres.sql");

/// A namespaced PostgreSQL store for browser flows and linked accounts.
///
/// Apply the schema migration before constructing a store. Every worker in
/// the same namespace needs the same OAuth registration and encryption keys.
#[derive(Clone)]
pub struct PostgresSocialiteStore {
    pool: PgPool,
    namespace: String,
    keys: Arc<KeyRing>,
    ttl_millis: i64,
}

impl PostgresSocialiteStore {
    /// Configure the shared store with an explicitly constructed encryption key ring.
    pub fn new(
        pool: PgPool,
        namespace: impl Into<String>,
        keys: KeyRing,
    ) -> Result<Self, SocialiteError> {
        let namespace = namespace.into();
        if namespace.trim().is_empty() || namespace.len() > 128 {
            return Err(SocialiteError::InvalidConfig(
                "Invalid Socialite database namespace".into(),
            ));
        }

        Ok(Self {
            pool,
            namespace,
            keys: Arc::new(keys),
            ttl_millis: 600_000,
        })
    }

    /// Change the lifetime for newly initiated flows. Existing deadlines are unchanged.
    pub fn with_ttl(mut self, ttl: Duration) -> Result<Self, SocialiteError> {
        self.ttl_millis = i64::try_from(ttl.as_millis())
            .ok()
            .filter(|millis| *millis > 0)
            .ok_or_else(|| {
                SocialiteError::InvalidConfig("Invalid Socialite flow lifetime".into())
            })?;
        Ok(self)
    }

    /// Delete expired browser flows in this namespace. Expired flows are
    /// rejected regardless of when cleanup is scheduled.
    pub async fn cleanup_expired(&self) -> Result<u64, SocialiteError> {
        let result = sqlx::query(
            "DELETE FROM rf_socialite_browser_flows
             WHERE namespace = $1 AND expires_at <= clock_timestamp()",
        )
        .bind(&self.namespace)
        .execute(&self.pool)
        .await
        .map_err(storage_error)?;
        Ok(result.rows_affected())
    }

    async fn insert_flow(&self, state: &str, flow: BrowserFlow) -> Result<(), SocialiteError> {
        let link_owner = match flow.purpose {
            FlowPurpose::SignIn => None,
            FlowPurpose::Link(owner) => Some(owner),
        };
        let identity = FlowIdentity {
            namespace: self.namespace.clone(),
            state_digest: digest(state),
            session_digest: flow.session,
            provider: flow.provider,
            link_owner,
        };
        let payload = FlowPayload {
            identity,
            registration: flow.driver.registration_digest()?,
            verifier: flow.driver.stored_verifier().map(str::to_owned),
        };
        let sealed = self.seal(&payload)?;
        let identity = &payload.identity;

        sqlx::query(
            "INSERT INTO rf_socialite_browser_flows
                (namespace, state_digest, session_digest, provider, link_owner, encrypted_flow, expires_at)
             VALUES ($1, $2, $3, $4, $5, $6, clock_timestamp() + $7::bigint * INTERVAL '1 millisecond')",
        )
        .bind(&identity.namespace)
        .bind(&identity.state_digest[..])
        .bind(&identity.session_digest[..])
        .bind(&identity.provider)
        .bind(identity.link_owner)
        .bind(sealed)
        .bind(self.ttl_millis)
        .execute(&self.pool)
        .await
        .map_err(storage_error)?;
        Ok(())
    }

    async fn consume_flow(
        &self,
        manager: &SocialiteManager,
        state: &str,
        provider: &str,
        local_user: Option<i64>,
    ) -> Result<(Driver, FlowPurpose), SocialiteError> {
        if state.len() != 43
            || !state
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err(invalid_callback());
        }
        let state_digest = digest(state);
        let session_digest = manager.session_binding()?;
        let provider = provider.to_ascii_lowercase();

        let mut transaction = self.pool.begin().await.map_err(storage_error)?;
        let (link_owner, sealed) = sqlx::query_as::<_, (Option<i64>, String)>(
            "WITH locked AS MATERIALIZED (
                 SELECT expires_at FROM rf_socialite_browser_flows
                 WHERE namespace = $1 AND state_digest = $2 AND session_digest = $3 AND provider = $4
                   AND (link_owner IS NULL OR link_owner = $5)
                 FOR UPDATE
             )
             DELETE FROM rf_socialite_browser_flows AS flow USING locked
             WHERE flow.namespace = $1 AND flow.state_digest = $2
               AND locked.expires_at > clock_timestamp()
             RETURNING flow.link_owner, flow.encrypted_flow",
        )
        .bind(&self.namespace)
        .bind(&state_digest[..])
        .bind(&session_digest[..])
        .bind(&provider)
        .bind(local_user)
        .fetch_optional(&mut *transaction)
        .await
        .map_err(storage_error)?
        .ok_or_else(invalid_callback)?;

        let payload: FlowPayload = self.open(&sealed)?;
        let expected = FlowIdentity {
            namespace: self.namespace.clone(),
            state_digest,
            session_digest,
            provider,
            link_owner,
        };
        let mut driver = manager
            .driver(&expected.provider)?
            .state(state.to_owned())
            .build()?;
        if payload.identity != expected || payload.registration != driver.registration_digest()? {
            return Err(invalid_callback());
        }
        driver.restore_verifier(payload.verifier)?;
        // A decryption or registration error rolls back the deletion. Once committed,
        // failure at the remote provider cannot make the authorization replayable.
        transaction.commit().await.map_err(storage_error)?;
        Ok((
            driver,
            link_owner.map_or(FlowPurpose::SignIn, FlowPurpose::Link),
        ))
    }

    fn seal(&self, payload: &impl Serialize) -> Result<String, SocialiteError> {
        let value = serde_json::to_string(payload).map_err(storage_error)?;
        self.keys.encrypt(&value).map_err(storage_error)
    }

    fn open<T: DeserializeOwned>(&self, ciphertext: &str) -> Result<T, SocialiteError> {
        let value = self.keys.decrypt(ciphertext).map_err(storage_error)?;
        serde_json::from_str(&value).map_err(storage_error)
    }
}

/// The asynchronous browser API using a shared PostgreSQL store.
///
/// The synchronous memory-backed helpers in [`crate::routes`] remain available.
#[derive(Clone)]
pub struct PostgresSocialite {
    manager: SocialiteManager,
    store: PostgresSocialiteStore,
}

impl PostgresSocialite {
    pub fn new(manager: SocialiteManager, store: PostgresSocialiteStore) -> Self {
        Self { manager, store }
    }

    /// Begin login using an application-validated opaque browser session ID.
    pub async fn redirect_to_provider(
        &self,
        session_id: &str,
        provider: &str,
        use_pkce: bool,
    ) -> Result<String, SocialiteError> {
        self.redirect(session_id, provider, use_pkce, FlowPurpose::SignIn)
            .await
    }

    /// Begin a Slack bot installation using a shared, expiring browser flow.
    pub async fn redirect_to_install_slack_bot(
        &self,
        session_id: &str,
    ) -> Result<String, SocialiteError> {
        self.redirect(session_id, "slack-bot", false, FlowPurpose::SignIn)
            .await
    }

    /// Complete a Slack bot installation on any replica with the same registration.
    pub async fn handle_slack_bot_installation(
        &self,
        session_id: &str,
        params: CallbackParams,
    ) -> Result<crate::SlackBotInstallation, SocialiteError> {
        let manager = self.manager.for_session(session_id)?;
        let state = params.state.as_deref().ok_or_else(invalid_callback)?;
        let (driver, purpose) = self
            .store
            .consume_flow(&manager, state, "slack-bot", None)
            .await?;
        if purpose != FlowPurpose::SignIn {
            return Err(invalid_callback());
        }
        crate::routes::exchange_slack_installation(driver, params).await
    }

    /// Begin a link using the currently authenticated user and a CSRF-protected request.
    pub async fn redirect_to_link_account(
        &self,
        session_id: &str,
        provider: &str,
        local_user: i64,
        use_pkce: bool,
    ) -> Result<String, SocialiteError> {
        check_local_user(local_user)?;
        self.redirect(
            session_id,
            provider,
            use_pkce,
            FlowPurpose::Link(local_user),
        )
        .await
    }

    async fn redirect(
        &self,
        session_id: &str,
        provider: &str,
        use_pkce: bool,
        purpose: FlowPurpose,
    ) -> Result<String, SocialiteError> {
        let manager = self.manager.for_session(session_id)?;
        let (state, url, flow) = prepare_redirect(&manager, provider, use_pkce, purpose)?;
        self.store.insert_flow(&state, flow).await?;
        Ok(url)
    }

    /// Finish login or linking on any worker that shares the store and registration.
    ///
    /// Use the validated session and current local user. For a link, the local
    /// user must be the same one who initiated it. Link results go to the same
    /// encrypted PostgreSQL store.
    pub async fn handle_browser_callback(
        &self,
        session_id: &str,
        provider: &str,
        params: CallbackParams,
        local_user: Option<i64>,
    ) -> Result<CallbackOutcome, SocialiteError> {
        let manager = self.manager.for_session(session_id)?;
        let state = params.state.as_deref().ok_or_else(invalid_callback)?;
        let (driver, purpose) = self
            .store
            .consume_flow(&manager, state, provider, local_user)
            .await?;
        let (user, token) = exchange_callback(driver, params).await?;
        complete_browser_flow(user, token, purpose, &self.store).await
    }
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct FlowIdentity {
    namespace: String,
    state_digest: [u8; 32],
    session_digest: SessionBinding,
    provider: String,
    link_owner: Option<i64>,
}

#[derive(Serialize, Deserialize)]
struct FlowPayload {
    identity: FlowIdentity,
    registration: [u8; 32],
    verifier: Option<String>,
}

fn digest(state: &str) -> [u8; 32] {
    Sha256::digest(state.as_bytes()).into()
}

fn storage_error(_: impl std::fmt::Display) -> SocialiteError {
    SocialiteError::OAuthError("Socialite storage operation failed".into())
}
