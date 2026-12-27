//! HTTP session storage and cookie configuration.

use std::{sync::Arc, time::Duration};

use axum::http::HeaderName;
use cookie::Cookie;

use super::driver::{SessionError, SessionResult};
use super::http_store::{HttpSessionStore, MemorySessions};

/// Session cookie configuration.
#[derive(Clone, Debug)]
pub struct SessionConfig {
    /// Cookie name for session ID
    pub cookie_name: String,
    /// Cookie lifetime in seconds (None = session cookie)
    pub lifetime: Option<i64>,
    /// Cookie path
    pub path: String,
    /// Cookie domain
    pub domain: Option<String>,
    /// Secure flag (HTTPS only)
    pub secure: bool,
    /// HTTP only flag
    pub http_only: bool,
    /// SameSite policy
    pub same_site: SameSite,
}

/// SameSite cookie policy.
#[derive(Clone, Debug)]
pub enum SameSite {
    Strict,
    Lax,
    None,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            cookie_name: "session_id".to_string(),
            lifetime: Some(7200), // 2 hours
            path: "/".to_string(),
            domain: None,
            secure: false,
            http_only: true,
            same_site: SameSite::Lax,
        }
    }
}

impl SessionConfig {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cookie_name(mut self, name: impl Into<String>) -> Self {
        self.cookie_name = name.into();
        self
    }

    pub fn lifetime(mut self, seconds: i64) -> Self {
        self.lifetime = Some(seconds);
        self
    }

    pub fn session_cookie(mut self) -> Self {
        self.lifetime = None;
        self
    }

    pub fn path(mut self, path: impl Into<String>) -> Self {
        self.path = path.into();
        self
    }

    pub fn domain(mut self, domain: impl Into<String>) -> Self {
        self.domain = Some(domain.into());
        self
    }

    pub fn secure(mut self, secure: bool) -> Self {
        self.secure = secure;
        self
    }

    pub fn http_only(mut self, http_only: bool) -> Self {
        self.http_only = http_only;
        self
    }

    pub fn same_site(mut self, same_site: SameSite) -> Self {
        self.same_site = same_site;
        self
    }
}

/// Storage and cookie policy for an HTTP session layer.
///
/// Clone this state and wire it into Axum with [`crate::session_scope_with`].
/// The cookie lifetime controls the browser cookie. The idle lifetime controls
/// when stored sessions stop being accepted.
#[derive(Clone)]
pub struct SessionMiddleware {
    pub(crate) store: HttpSessionStore,
    pub(crate) cookie: Cookie<'static>,
    pub(crate) idle_millis: i64,
}

impl SessionMiddleware {
    /// Configure a process-local store. All workers in this process must share
    /// clones of this state to share sessions.
    pub fn memory(config: SessionConfig, idle_lifetime: Duration) -> SessionResult<Self> {
        Self::new(
            HttpSessionStore::Memory(Arc::new(MemorySessions::default())),
            config,
            idle_lifetime,
        )
    }

    /// Share HTTP sessions through a SQLite database.
    ///
    /// Pass the same database and namespace to every worker of an application.
    /// Use distinct namespaces for independent applications sharing a database.
    /// The database needs writable storage. A persistent database file is
    /// required for sessions to survive process restarts.
    ///
    /// The constructor creates the session table and expiry index if needed.
    /// Call [`Self::prune_expired`] periodically to reclaim expired rows.
    #[cfg(feature = "session-sqlite")]
    pub async fn sqlite(
        pool: sqlx::SqlitePool,
        namespace: impl Into<String>,
        config: SessionConfig,
        idle_lifetime: Duration,
    ) -> SessionResult<Self> {
        let namespace = namespace.into();
        if namespace.trim().is_empty() {
            return Err(invalid_config("SQLite namespace is required"));
        }
        let cookie = session_cookie(config)?;
        let idle_millis = idle_millis(idle_lifetime)?;
        let store =
            HttpSessionStore::Sqlite(super::sqlite::SqliteSessions::new(pool, namespace).await?);
        Ok(Self {
            store,
            cookie,
            idle_millis,
        })
    }

    /// Share sessions across PostgreSQL-backed workers and replicas.
    ///
    /// Use the same database, schema search path, and namespace on every replica.
    /// The constructor initializes the session table and expiry index in the
    /// current schema. Use a namespace distinct from other applications sharing
    /// that schema. Call [`Self::prune_expired`] periodically.
    #[cfg(feature = "session-postgres")]
    pub async fn postgres(
        pool: sqlx::PgPool,
        namespace: impl Into<String>,
        config: SessionConfig,
        idle_lifetime: Duration,
    ) -> SessionResult<Self> {
        let namespace = namespace.into();
        if namespace.trim().is_empty() {
            return Err(invalid_config("PostgreSQL namespace is required"));
        }
        let cookie = session_cookie(config)?;
        let idle_millis = idle_millis(idle_lifetime)?;
        let store = HttpSessionStore::Postgres(
            super::postgres::PostgresSessions::new(pool, namespace).await?,
        );
        Ok(Self {
            store,
            cookie,
            idle_millis,
        })
    }

    /// Share HTTP sessions and their CSRF tokens through one Redis deployment.
    ///
    /// All replicas must use the same database and namespace. Redis enforces
    /// idle expiry and atomically applies session rotation and revisions.
    /// Use an application-specific namespace with letters, digits, dashes or underscores.
    #[cfg(feature = "session-redis")]
    pub async fn redis(
        client: redis::Client,
        namespace: impl Into<String>,
        config: SessionConfig,
        idle_lifetime: Duration,
    ) -> SessionResult<Self> {
        let namespace = namespace.into();
        if namespace.is_empty()
            || namespace.len() > 100
            || !namespace
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err(invalid_config("invalid Redis namespace"));
        }
        let cookie = session_cookie(config)?;
        let idle_millis = idle_millis(idle_lifetime)?;
        if idle_millis > 365 * 24 * 60 * 60 * 1000 {
            return Err(invalid_config(
                "Redis idle lifetime must not exceed 365 days",
            ));
        }
        let store = HttpSessionStore::Redis(Arc::new(
            super::redis::RedisSessions::new(client, namespace).await?,
        ));
        Ok(Self {
            store,
            cookie,
            idle_millis,
        })
    }

    pub(crate) fn new(
        store: HttpSessionStore,
        config: SessionConfig,
        idle_lifetime: Duration,
    ) -> SessionResult<Self> {
        Ok(Self {
            store,
            cookie: session_cookie(config)?,
            idle_millis: idle_millis(idle_lifetime)?,
        })
    }

    /// Delete expired rows from the configured store and return their count.
    pub async fn prune_expired(&self) -> SessionResult<u64> {
        self.store.prune().await
    }
}

fn idle_millis(lifetime: Duration) -> SessionResult<i64> {
    i64::try_from(lifetime.as_millis())
        .ok()
        .filter(|millis| *millis > 0)
        .ok_or_else(|| invalid_config("idle lifetime must fit in at least one millisecond"))
}

fn invalid_config(message: &str) -> SessionError {
    SessionError::StorageError(format!("invalid session configuration: {message}"))
}

fn session_cookie(config: SessionConfig) -> SessionResult<Cookie<'static>> {
    if HeaderName::from_bytes(config.cookie_name.as_bytes()).is_err()
        || config.cookie_name.starts_with(':')
    {
        return Err(invalid_config("invalid cookie name"));
    }
    if !config.path.starts_with('/')
        || !config
            .path
            .bytes()
            .all(|byte| (0x20..=0x7e).contains(&byte) && byte != b';')
    {
        return Err(invalid_config("invalid cookie path"));
    }
    if config.domain.as_ref().is_some_and(|domain| {
        domain.is_empty()
            || !domain
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b".-".contains(&byte))
    }) {
        return Err(invalid_config("invalid cookie domain"));
    }
    let name = config.cookie_name.to_ascii_lowercase();
    let host_only = name.starts_with("__host-");
    let requires_secure =
        host_only || name.starts_with("__secure-") || matches!(config.same_site, SameSite::None);
    if (requires_secure && !config.secure)
        || (host_only && (config.domain.is_some() || config.path != "/"))
    {
        return Err(invalid_config(
            "cookie prefix and SameSite require a compatible secure policy",
        ));
    }
    let same_site = match config.same_site {
        SameSite::Strict => cookie::SameSite::Strict,
        SameSite::Lax => cookie::SameSite::Lax,
        SameSite::None => cookie::SameSite::None,
    };
    let mut builder = Cookie::build((config.cookie_name, ""))
        .path(config.path)
        .secure(config.secure)
        .http_only(config.http_only)
        .same_site(same_site);
    if let Some(domain) = config.domain {
        builder = builder.domain(domain);
    }
    if let Some(lifetime) = config.lifetime {
        if lifetime <= 0 {
            return Err(invalid_config("cookie lifetime must be positive"));
        }
        builder = builder.max_age(cookie::time::Duration::seconds(lifetime));
    }
    Ok(builder.build())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_cookie_policy_fails_during_configuration() {
        for config in [
            SessionConfig::new().cookie_name("bad;name"),
            SessionConfig::new().same_site(SameSite::None),
            SessionConfig::new()
                .cookie_name("__Host-rf")
                .secure(true)
                .domain("example.test"),
            SessionConfig::new().path("/account; Secure"),
            SessionConfig::new().domain("example.test;Path=/"),
            SessionConfig::new().lifetime(0),
        ] {
            assert!(SessionMiddleware::memory(config, Duration::from_secs(60)).is_err());
        }
        assert!(SessionMiddleware::memory(SessionConfig::new(), Duration::ZERO).is_err());
        assert!(SessionMiddleware::memory(
            SessionConfig::new()
                .cookie_name("__Host-rf")
                .secure(true)
                .same_site(SameSite::None),
            Duration::from_secs(60),
        )
        .is_ok());
    }

    #[test]
    fn test_session_config_builder() {
        let config = SessionConfig::new()
            .cookie_name("my_session")
            .lifetime(3600)
            .path("/app")
            .domain("example.com")
            .secure(true)
            .http_only(true)
            .same_site(SameSite::Strict);

        assert_eq!(config.cookie_name, "my_session");
        assert_eq!(config.lifetime, Some(3600));
        assert_eq!(config.path, "/app");
        assert_eq!(config.domain, Some("example.com".to_string()));
        assert!(config.secure);
        assert!(config.http_only);
    }

    #[test]
    fn test_session_config_session_cookie() {
        let config = SessionConfig::new().session_cookie();
        assert!(config.lifetime.is_none());
    }
}
