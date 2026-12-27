//! Laravel-style session facade for the current HTTP request.
//!
//! Wire [`session_scope`] for process-local HTTP sessions, or
//! [`session_scope_with`] for a configured [`SessionMiddleware`]. The optional
//! `session-sqlite` and `session-postgres` features share sessions among
//! workers using the same database and application namespace.
//!
//! The facade operates on a request-local snapshot. Middleware commits the
//! snapshot and issues a cookie before returning the handler's response.
//! Requests that race with an update, invalidation, or expiry can receive
//! HTTP 409. The handler may already have performed application operations.
//!
//! Call [`SessionFacade::regenerate`] after successful authentication.
//! [`SessionFacade::invalidate`] clears all values and issues a fresh anonymous
//! session ID after logout. Both operations revoke the original ID on commit.
//! [`SessionFacade::flash`] survives through the next request.
//!
//! ```no_run
//! use axum::{middleware::from_fn_with_state, routing::get, Router};
//! use rf_web::{session_scope_with, SessionConfig, SessionFacade, SessionMiddleware};
//! use std::time::Duration;
//!
//! # fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let sessions = SessionMiddleware::memory(
//!     SessionConfig::new().cookie_name("rf_session").session_cookie(),
//!     Duration::from_secs(3600),
//! )?;
//! let _router: Router = Router::new()
//!     .route("/", get(|| async { SessionFacade::id().unwrap() }))
//!     .layer(from_fn_with_state(sessions, session_scope_with));
//! # Ok(())
//! # }
//! ```

use std::cell::RefCell;
use std::sync::{Arc, Once};
use std::time::Duration;

use axum::{
    extract::{Request, State},
    http::{header, HeaderValue, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use cookie::Cookie;
use once_cell::sync::Lazy;
use serde_json::Value;

use crate::csrf::CsrfToken;
use crate::session::{
    driver::SessionError,
    http_store::{
        unix_milliseconds, HttpSessionStore, MemorySessions, RequestSession, SessionData,
    },
    SessionConfig, SessionMiddleware, SessionStore,
};

const DEFAULT_SESSION_LIFETIME: Duration = Duration::from_secs(86_400);
const GC_INTERVAL: Duration = Duration::from_secs(15 * 60);
static DEFAULT_STORE: Lazy<Arc<MemorySessions>> = Lazy::new(|| Arc::new(MemorySessions::default()));

tokio::task_local! {
    static CURRENT_SESSION: RefCell<Option<RequestSession>>;
}

/// Evict expired sessions from the default process-local store.
pub fn sweep_sessions() {
    DEFAULT_STORE.prune(unix_milliseconds());
}

fn ensure_gc_started() {
    static GC_INIT: Once = Once::new();
    GC_INIT.call_once(|| {
        tokio::spawn(async {
            loop {
                tokio::time::sleep(GC_INTERVAL).await;
                sweep_sessions();
            }
        });
    });
}

fn current_session<R>(f: impl FnOnce(&mut RequestSession) -> R) -> Option<R> {
    CURRENT_SESSION
        .try_with(|cell| cell.borrow_mut().as_mut().map(f))
        .ok()
        .flatten()
}

fn with_session<R>(f: impl FnOnce(&mut RequestSession) -> R) -> R {
    current_session(f).expect(
        "SessionFacade used without the session_scope middleware — add session_scope or session_scope_with to your router",
    )
}

fn take_session() -> RequestSession {
    CURRENT_SESSION.with(|cell| {
        cell.borrow_mut()
            .take()
            .expect("a request session is in scope")
    })
}

fn incoming_session_id(req: &Request, name: &str) -> Option<String> {
    let mut ids = req
        .headers()
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(Cookie::split_parse)
        .filter_map(Result::ok)
        .filter(|cookie| cookie.name() == name);

    let candidate = ids.next()?;
    // Ambiguous names can come from cookies set on conflicting paths or domains.
    // Only reuse a single canonical, server-generated identifier.
    if ids.next().is_some() || candidate.value().len() != 43 {
        return None;
    }
    let mut bytes = [0; 33];
    match URL_SAFE_NO_PAD.decode_slice(candidate.value(), &mut bytes) {
        Ok(32) => Some(candidate.value().to_owned()),
        _ => None,
    }
}

/// Check whether the current task is running inside an HTTP session scope.
pub fn in_session_scope() -> bool {
    CURRENT_SESSION
        .try_with(|session| session.borrow().is_some())
        .unwrap_or_default()
}

pub(crate) fn session_csrf_token(lifetime: jiff::SignedDuration) -> Option<CsrfToken> {
    current_session(|session| {
        if let Some(token) = &session.data.csrf_token {
            if !token.is_expired_with_duration(lifetime) {
                return token.clone();
            }
        }
        session.dirty = true;
        session
            .data
            .csrf_token
            .insert(CsrfToken::generate())
            .clone()
    })
}

pub(crate) fn validate_session_csrf_token(input: &str, lifetime: jiff::SignedDuration) -> bool {
    current_session(|session| {
        session
            .data
            .csrf_token
            .as_ref()
            .is_some_and(|token| token.verify_with_lifetime(input, lifetime))
    })
    .unwrap_or_default()
}

/// Establish a session using the default in-process store and the `rf_session`
/// cookie. `SESSION_LIFETIME_SECS` sets the idle lifetime (24 hours by default).
/// `APP_ENV=production` or `SESSION_SECURE=true` marks the cookie Secure.
///
/// Use [`session_scope_with`] when workers must share persistent storage.
pub async fn session_scope(req: Request, next: Next) -> Response {
    ensure_gc_started();
    let config = SessionConfig::new()
        .cookie_name("rf_session")
        .session_cookie()
        .secure(
            std::env::var("APP_ENV").as_deref() == Ok("production")
                || std::env::var("SESSION_SECURE").as_deref() == Ok("true"),
        );
    let lifetime = std::env::var("SESSION_LIFETIME_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_secs)
        .filter(|value| value.as_millis() <= i64::MAX as u128)
        .unwrap_or(DEFAULT_SESSION_LIFETIME);

    match SessionMiddleware::new(
        HttpSessionStore::Memory(DEFAULT_STORE.clone()),
        config,
        lifetime,
    ) {
        Ok(middleware) => run_session(middleware, req, next).await,
        Err(error) => storage_unavailable(error),
    }
}

/// Establish a session using application-supplied storage and cookie options.
///
/// Add to Axum with `middleware::from_fn_with_state(sessions, session_scope_with)`.
/// Layer this middleware outside session-bound CSRF protection.
pub async fn session_scope_with(
    State(middleware): State<SessionMiddleware>,
    req: Request,
    next: Next,
) -> Response {
    run_session(middleware, req, next).await
}

/// A session scope that serializes requests sharing one cookie across replicas.
/// Use a dedicated PostgreSQL lock pool so waiting requests cannot exhaust
/// the connection pool used by handlers or session writes.
#[cfg(feature = "session-postgres")]
#[derive(Clone)]
pub struct PostgresSessionBlocking {
    session: SessionMiddleware,
    lock_pool: sqlx::PgPool,
    namespace: String,
    wait: Duration,
}

#[cfg(feature = "session-postgres")]
impl PostgresSessionBlocking {
    /// All replicas must use the same lock database and namespace for a session store.
    pub fn new(
        session: SessionMiddleware,
        lock_pool: sqlx::PgPool,
        namespace: impl Into<String>,
        wait: Duration,
    ) -> Result<Self, SessionError> {
        let namespace = namespace.into();
        if namespace.trim().is_empty() || !(1..=60_000).contains(&wait.as_millis()) {
            return Err(SessionError::StorageError(
                "Invalid PostgreSQL session lock namespace or timeout".into(),
            ));
        }
        Ok(Self {
            session,
            lock_pool,
            namespace,
            wait,
        })
    }

    /// Use with Axum's `from_fn_with_state` in place of `session_scope_with`.
    /// Place it outside session-bound CSRF protection.
    pub async fn layer(State(config): State<Self>, req: Request, next: Next) -> Response {
        let Some(id) = incoming_session_id(&req, config.session.cookie.name()) else {
            return run_session(config.session, req, next).await;
        };
        let lock = tokio::time::timeout(config.wait, async {
            let mut transaction = config.lock_pool.begin().await?;
            sqlx::query("SELECT set_config('lock_timeout', $1, true)")
                .bind(format!("{}ms", config.wait.as_millis()))
                .execute(&mut *transaction)
                .await?;
            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 1380336200))")
                .bind(format!(
                    "{}:{}:{id}",
                    config.namespace.len(),
                    config.namespace
                ))
                .execute(&mut *transaction)
                .await?;
            Ok::<_, sqlx::Error>(transaction)
        })
        .await;
        let transaction = match lock {
            Ok(Ok(transaction)) => transaction,
            Ok(Err(error))
                if error
                    .as_database_error()
                    .is_none_or(|error| error.code().as_deref() != Some("55P03")) =>
            {
                return storage_unavailable(SessionError::StorageError(error.to_string()));
            }
            _ => return (StatusCode::CONFLICT, "Session is busy").into_response(),
        };
        let response = run_session(config.session, req, next).await;
        if let Err(error) = transaction.rollback().await {
            tracing::warn!(%error, "PostgreSQL session lock release failed");
        }
        response
    }
}

#[derive(Clone)]
struct HttpSessionScope;

async fn run_session(middleware: SessionMiddleware, mut req: Request, next: Next) -> Response {
    if req.extensions().get::<HttpSessionScope>().is_some() {
        tracing::error!("Multiple HTTP session layers configured for one request");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    req.extensions_mut().insert(HttpSessionScope);
    let session = if let Some(id) = incoming_session_id(&req, middleware.cookie.name()) {
        match middleware.store.load(&id).await {
            Ok(Some(row)) => Some(RequestSession::loaded(id, row)),
            Ok(None) => None,
            Err(error) => return storage_unavailable(error),
        }
    } else {
        None
    };
    let mut session = session.unwrap_or_else(|| RequestSession::new(SessionStore::generate_id()));
    session.age_flash();
    let (mut response, session) = CURRENT_SESSION
        .scope(RefCell::new(Some(session)), async move {
            let mut response = next.run(req).await;
            for (key, value) in rf_response::take_flash(&mut response) {
                SessionFacade::flash(key, Value::String(value));
            }
            (response, take_session())
        })
        .await;

    let mut cookie = middleware.cookie;
    cookie.set_value(session.id.clone());
    let Ok(mut cookie_header) = HeaderValue::from_str(&cookie.to_string()) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    cookie_header.set_sensitive(true);

    match middleware.store.save(session, middleware.idle_millis).await {
        Ok(true) => {
            response
                .headers_mut()
                .append(header::SET_COOKIE, cookie_header);
            response
        }
        Ok(false) => (
            StatusCode::CONFLICT,
            "Session changed or expired during the request",
        )
            .into_response(),
        Err(error) => storage_unavailable(error),
    }
}

fn storage_unavailable(error: SessionError) -> Response {
    tracing::error!(%error, "HTTP session storage failed");
    (
        StatusCode::SERVICE_UNAVAILABLE,
        "Session storage unavailable",
    )
        .into_response()
}

/// A static API for the current HTTP session snapshot.
///
/// Accessors and mutations require [`session_scope`] or [`session_scope_with`].
/// [`Self::id`], [`Self::regenerate`], and [`Self::invalidate`] can also be
/// called outside a session scope, where there is no session to act on.
pub struct SessionFacade;

impl SessionFacade {
    /// Get a value, including flash data visible on this request.
    pub fn get(key: &str) -> Option<Value> {
        with_session(|session| session.data.values.get(key).cloned())
    }

    /// Store a durable value, replacing any pending flash value at this key.
    pub fn put(key: impl Into<String>, value: Value) {
        let key = key.into();
        with_session(|session| {
            session.data.flash_new.remove(&key);
            session.data.flash_old.remove(&key);
            session.data.values.insert(key, value);
            session.dirty = true;
        });
    }

    /// Snapshot the durable and flash values visible to the current request.
    pub fn all() -> std::collections::HashMap<String, Value> {
        with_session(|session| session.data.values.clone())
    }

    /// Test for a durable or flash value in this session.
    pub fn has(key: &str) -> bool {
        with_session(|session| session.data.values.contains_key(key))
    }

    /// Remove a value from this session.
    pub fn forget(key: &str) {
        with_session(|session| {
            session.data.values.remove(key);
            session.data.flash_new.remove(key);
            session.data.flash_old.remove(key);
            session.dirty = true;
        });
    }

    /// Clear session values, flash values, and the CSRF token while keeping the ID.
    pub fn flush() {
        with_session(|session| {
            session.data = SessionData::default();
            session.dirty = true;
        });
    }

    /// Store a value that remains available through the next request.
    pub fn flash(key: impl Into<String>, value: Value) {
        let key = key.into();
        with_session(|session| {
            session.data.values.insert(key.clone(), value);
            session.data.flash_new.insert(key);
            session.dirty = true;
        });
    }

    /// Flash redirect fields together without replacing durable session data.
    pub fn flash_many(fields: std::collections::HashMap<String, Value>) {
        with_session(|session| {
            let data = &mut session.data;
            for (key, value) in fields {
                if data.values.contains_key(&key)
                    && !data.flash_old.contains(&key)
                    && !data.flash_new.contains(&key)
                {
                    continue;
                }
                data.values.insert(key.clone(), value);
                data.flash_new.insert(key);
                session.dirty = true;
            }
        });
    }

    /// Get an input string from a redirect in the active session.
    pub fn old(key: &str) -> Option<String> {
        Self::get("_old_input")?
            .get(key)?
            .as_str()
            .map(str::to_owned)
    }

    /// Keep one incoming flash value for one more request.
    pub fn keep(key: &str) {
        with_session(|session| {
            if session.data.flash_old.remove(key) {
                session.data.flash_new.insert(key.to_owned());
                session.dirty = true;
            }
        });
    }

    /// Keep every incoming flash value for one more request.
    pub fn reflash() {
        with_session(|session| {
            let data = &mut session.data;
            if !data.flash_old.is_empty() {
                data.flash_new.extend(data.flash_old.drain());
                session.dirty = true;
            }
        });
    }

    /// Return only the flash data visible to this request.
    pub fn flashed() -> std::collections::HashMap<String, Value> {
        with_session(|session| {
            let data = &session.data;
            data.flash_new
                .union(&data.flash_old)
                .filter_map(|key| data.values.get(key).map(|v| (key.clone(), v.clone())))
                .collect()
        })
    }

    /// Clear incoming and outgoing flash values without touching durable data.
    pub fn clear_flash() {
        with_session(|session| {
            let data = &mut session.data;
            for key in data.flash_new.drain().chain(data.flash_old.drain()) {
                data.values.remove(&key);
                session.dirty = true;
            }
        });
    }

    /// Rotate the session ID and renew the CSRF token on next use.
    /// Values and flash data survive the rotation.
    pub fn regenerate() {
        current_session(|session| session.rotate(false));
    }

    /// Clear the session and issue a fresh ID. Use this after logout.
    pub fn invalidate() {
        current_session(|session| session.rotate(true));
    }

    /// Return the current session ID when a request session is active.
    pub fn id() -> Option<String> {
        current_session(|session| session.id.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn in_session<R>(id: &str, f: impl FnOnce() -> R) -> R {
        let now = unix_milliseconds();
        let session = match DEFAULT_STORE.load(id, now) {
            Some(row) => RequestSession::loaded(id.to_owned(), row),
            None => {
                let mut records = DEFAULT_STORE.records.write().unwrap();
                if records.get(id).is_some_and(|row| row.expires_at <= now) {
                    records.remove(id);
                }
                RequestSession::new(id.to_owned())
            }
        };
        let (output, session) =
            CURRENT_SESSION.sync_scope(RefCell::new(Some(session)), || (f(), take_session()));
        assert!(DEFAULT_STORE.save(
            session,
            now,
            now + DEFAULT_SESSION_LIFETIME.as_millis() as i64
        ));
        output
    }

    fn expire_session_for_test(id: &str) {
        DEFAULT_STORE
            .records
            .write()
            .unwrap()
            .get_mut(id)
            .unwrap()
            .expires_at = 0;
    }

    fn age_flash_for_test(id: &str) {
        let now = unix_milliseconds();
        let row = DEFAULT_STORE.load(id, now).unwrap();
        let expires_at = row.expires_at;
        let mut session = RequestSession::loaded(id.to_owned(), row);
        session.age_flash();
        assert!(DEFAULT_STORE.save(session, now, expires_at));
    }

    #[test]
    fn test_session_put_and_get() {
        in_session("t_put_get", || {
            SessionFacade::put("test_key", json!("test_value"));
            assert_eq!(SessionFacade::get("test_key"), Some(json!("test_value")));
        });
    }

    #[test]
    fn test_session_has() {
        in_session("t_has", || {
            SessionFacade::put("exists", json!(true));
            assert!(SessionFacade::has("exists"));
        });
    }

    #[test]
    fn test_session_forget() {
        in_session("t_forget", || {
            SessionFacade::put("to_forget", json!("value"));
            SessionFacade::forget("to_forget");
            assert!(!SessionFacade::has("to_forget"));
        });
    }

    #[test]
    fn test_session_flush() {
        in_session("t_flush", || {
            SessionFacade::put("key1", json!("value1"));
            SessionFacade::put("key2", json!("value2"));
            SessionFacade::flush();
            assert!(!SessionFacade::has("key1"));
            assert!(!SessionFacade::has("key2"));
        });
    }

    #[test]
    fn test_session_flash() {
        in_session("t_flash", || {
            SessionFacade::flash("flash_key", json!("flash_value"));
            assert!(SessionFacade::has("flash_key"));
        });
    }

    #[test]
    fn test_sessions_are_isolated_per_id() {
        in_session("client_a", || SessionFacade::put("secret", json!("A")));
        // A different session id sees NOTHING from client A.
        in_session("client_b", || {
            assert!(
                !SessionFacade::has("secret"),
                "client B must not see A's data"
            );
            SessionFacade::put("secret", json!("B"));
            assert_eq!(SessionFacade::get("secret"), Some(json!("B")));
        });
        // Client A still sees only its own value.
        in_session("client_a", || {
            assert_eq!(SessionFacade::get("secret"), Some(json!("A")));
        });
    }

    #[test]
    fn test_flash_lives_exactly_one_request() {
        // Request 1: flash a value.
        in_session("flash_life", || {
            SessionFacade::flash("msg", json!("hi"));
        });
        // Request 2: age_flash runs at scope entry via `age_flash`; simulate the
        // middleware aging then read — value must be present.
        {
            age_flash_for_test("flash_life");
        }
        in_session("flash_life", || {
            assert_eq!(
                SessionFacade::get("msg"),
                Some(json!("hi")),
                "flash must survive to the next request"
            );
        });
        // Request 3: age again -> gone.
        {
            age_flash_for_test("flash_life");
        }
        in_session("flash_life", || {
            assert!(
                !SessionFacade::has("msg"),
                "flash must be cleared after one request"
            );
        });
    }

    #[test]
    fn test_in_session_scope_detects_scope() {
        assert!(!in_session_scope(), "no scope outside in_session helper");
        in_session("scope_detect", || {
            assert!(
                in_session_scope(),
                "in_session_scope() must return true inside scope"
            );
        });
    }

    // -----------------------------------------------------------------------
    // regenerate() tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_regenerate_changes_session_id() {
        in_session("regen_id", || {
            let old_id = SessionFacade::id().expect("must be in scope");
            SessionFacade::regenerate();
            let new_id = SessionFacade::id().expect("must be in scope after regenerate");
            assert_ne!(old_id, new_id, "regenerate must change the session id");
        });
    }

    #[test]
    fn test_regenerate_preserves_session_data() {
        in_session("regen_data", || {
            SessionFacade::put("role", json!("admin"));
            SessionFacade::put("user_id", json!(42));
            SessionFacade::regenerate();
            assert_eq!(
                SessionFacade::get("role"),
                Some(json!("admin")),
                "durable value must survive regeneration"
            );
            assert_eq!(
                SessionFacade::get("user_id"),
                Some(json!(42)),
                "durable value must survive regeneration"
            );
        });
    }

    #[test]
    fn test_regenerate_old_id_removed_from_store() {
        let (old_id, new_id) = in_session("regen_old_gone", || {
            SessionFacade::put("secret", json!("data"));
            let old_id = SessionFacade::id().unwrap();
            SessionFacade::regenerate();
            (old_id, SessionFacade::id().unwrap())
        });

        let store = DEFAULT_STORE.records.read().unwrap();
        assert!(!store.contains_key(&old_id));
        assert!(store[&new_id].data.values.contains_key("secret"));
    }

    #[test]
    fn test_regenerate_outside_scope_is_noop() {
        // regenerate() uses try_with() directly (no with_session call), so it
        // remains a deliberate no-op outside scope — there is nothing to migrate.
        SessionFacade::regenerate();
    }

    // -----------------------------------------------------------------------
    // Fail-fast tests: prove the process-global fallback is GONE.
    //
    // Each of these deliberately calls a SessionFacade method WITHOUT establishing
    // a session_scope.  The correct behavior is an immediate panic with a clear
    // diagnostic.  A silent return — or, worse, sharing a global session — is the
    // security bug the external review flagged: in a concurrent web server, a
    // global session shared by all callers bleeds one client's data into every
    // other client.
    // -----------------------------------------------------------------------

    /// Calling `SessionFacade::get` without a scope must panic, not return None
    /// from a process-global shared session.
    #[test]
    #[should_panic(expected = "SessionFacade used without the session_scope middleware")]
    fn test_get_without_scope_panics() {
        // No in_session() wrapper — deliberately outside any scope.
        let _ = SessionFacade::get("any_key");
    }

    /// Calling `SessionFacade::put` without a scope must panic.
    #[test]
    #[should_panic(expected = "SessionFacade used without the session_scope middleware")]
    fn test_put_without_scope_panics() {
        SessionFacade::put("key", json!("value"));
    }

    /// Calling `SessionFacade::has` without a scope must panic.
    #[test]
    #[should_panic(expected = "SessionFacade used without the session_scope middleware")]
    fn test_has_without_scope_panics() {
        let _ = SessionFacade::has("key");
    }

    /// Calling `SessionFacade::forget` without a scope must panic.
    #[test]
    #[should_panic(expected = "SessionFacade used without the session_scope middleware")]
    fn test_forget_without_scope_panics() {
        SessionFacade::forget("key");
    }

    /// Calling `SessionFacade::flush` without a scope must panic.
    #[test]
    #[should_panic(expected = "SessionFacade used without the session_scope middleware")]
    fn test_flush_without_scope_panics() {
        SessionFacade::flush();
    }

    /// Calling `SessionFacade::flash` without a scope must panic.
    #[test]
    #[should_panic(expected = "SessionFacade used without the session_scope middleware")]
    fn test_flash_without_scope_panics() {
        SessionFacade::flash("key", json!("value"));
    }

    /// Prove that two simulated concurrent clients (distinct scope ids) are fully
    /// isolated: value written under id A is never visible under id B, and vice versa.
    /// This is the per-client isolation guarantee the fail-fast change must not break.
    #[test]
    fn test_concurrent_clients_are_isolated() {
        // Client A writes a secret.
        in_session("iso_client_a", || {
            SessionFacade::put("secret", json!("only_for_A"));
        });

        // Client B has no session at all — it must see nothing from A.
        in_session("iso_client_b", || {
            assert!(
                !SessionFacade::has("secret"),
                "client B must not see client A's session data"
            );
            SessionFacade::put("secret", json!("only_for_B"));
        });

        // After B writes its own value, A's session is still intact.
        in_session("iso_client_a", || {
            assert_eq!(
                SessionFacade::get("secret"),
                Some(json!("only_for_A")),
                "client A's data must not be overwritten by client B"
            );
        });

        // And B's session is also intact.
        in_session("iso_client_b", || {
            assert_eq!(
                SessionFacade::get("secret"),
                Some(json!("only_for_B")),
                "client B must see only its own data"
            );
        });
    }

    // -----------------------------------------------------------------------
    // TTL / GC tests (Cycle-17 Item 2)
    // -----------------------------------------------------------------------

    /// An expired record loads as an empty session snapshot.
    #[test]
    fn test_expired_session_treated_as_absent() {
        let id = "ttl_expired_session";

        // Insert a session entry with a known value.
        in_session(id, || {
            SessionFacade::put("key", json!("should_disappear"));
        });
        assert!(
            DEFAULT_STORE.records.read().unwrap().contains_key(id),
            "session must be in the store after insert"
        );

        expire_session_for_test(id);

        in_session(id, || {
            assert!(
                !SessionFacade::has("key"),
                "expired session must be treated as absent — old value must not leak"
            );
        });
    }

    /// (b) sweep_sessions() removes expired entries and shrinks the map.
    ///
    /// Insert N sessions; age M of them past the lifetime; call sweep_sessions();
    /// verify the map has shrunk by exactly M.
    #[test]
    fn test_gc_sweep_removes_expired_entries() {
        let prefix = "sweep_test_";

        let total = 6usize;
        let to_expire = 4usize;

        // Insert `total` distinct sessions.
        for i in 0..total {
            let id = format!("{}{}", prefix, i);
            in_session(&id, || {
                SessionFacade::put("v", json!(i));
            });
        }

        // Record store size before eviction (may include other test sessions, so
        // count only the ones we just inserted).
        {
            let store = DEFAULT_STORE.records.read().unwrap();
            let our_count = (0..total)
                .filter(|i| store.contains_key(&format!("{}{}", prefix, i)))
                .count();
            assert_eq!(
                our_count, total,
                "all {total} sessions must be present before sweep"
            );
        }

        // Age the first `to_expire` sessions past the lifetime.
        for i in 0..to_expire {
            let id = format!("{}{}", prefix, i);
            expire_session_for_test(&id);
        }

        // Run the sweeper directly (no tokio runtime required in this sync test).
        sweep_sessions();

        // The expired sessions must be gone; the live ones must remain.
        {
            let store = DEFAULT_STORE.records.read().unwrap();
            for i in 0..to_expire {
                let id = format!("{}{}", prefix, i);
                assert!(
                    !store.contains_key(&id),
                    "session {id} was expired and must have been removed by sweep"
                );
            }
            for i in to_expire..total {
                let id = format!("{}{}", prefix, i);
                assert!(
                    store.contains_key(&id),
                    "session {id} was NOT expired and must still be present after sweep"
                );
            }
        }
    }

    /// (c) A live (non-expired) session is unaffected by sweep and remains fully
    /// accessible with all its data intact, and remains isolated from other clients.
    #[test]
    fn test_live_session_survives_sweep_and_stays_isolated() {
        let live_id = "live_session_survives";
        let dead_id = "dead_session_evicted";
        let other_id = "other_live_session";

        // Insert three sessions.
        in_session(live_id, || {
            SessionFacade::put("role", json!("admin"));
            SessionFacade::put("user", json!(7));
        });
        in_session(dead_id, || {
            SessionFacade::put("secret", json!("gone"));
        });
        in_session(other_id, || {
            SessionFacade::put("data", json!("also_survives"));
        });

        // Age only the dead session.
        expire_session_for_test(dead_id);

        // Sweep: dead_id should be evicted, others remain.
        sweep_sessions();

        // The dead session is gone.
        assert!(
            !DEFAULT_STORE.records.read().unwrap().contains_key(dead_id),
            "expired session must be removed by sweep"
        );

        // The live session still has all its data.
        in_session(live_id, || {
            assert_eq!(
                SessionFacade::get("role"),
                Some(json!("admin")),
                "live session: 'role' must survive sweep"
            );
            assert_eq!(
                SessionFacade::get("user"),
                Some(json!(7)),
                "live session: 'user' must survive sweep"
            );
        });

        // The other live session is also intact and isolated from live_id.
        in_session(other_id, || {
            assert_eq!(
                SessionFacade::get("data"),
                Some(json!("also_survives")),
                "other live session must survive sweep"
            );
            assert!(
                !SessionFacade::has("role"),
                "other session must not see live_id's 'role'"
            );
        });
    }
}
