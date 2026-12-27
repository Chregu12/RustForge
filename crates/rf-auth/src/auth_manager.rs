//! Request-scoped authentication manager.
//!
//! The authenticated user is held in a **per-request** task-local scope, not a
//! single process-global instance, so concurrent requests can never see each
//! other's login state. `GLOBAL_AUTH.read()/.write()` and `AuthManager` are
//! thin proxies over the active scope. Establish a scope per request with
//! [`with_auth_scope`] (or the [`crate::middleware`] auth-scope middleware).
//!
//! Every Auth facade method and `AuthManager` method that reads/writes auth
//! state **panics** when called outside a scope. This makes a missing-middleware
//! bug loud instead of silently returning a process-global answer. CLI and test
//! code must establish its own scope with [`with_auth_scope_sync`].

use crate::password::PasswordHasher;
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cell::RefCell;
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, RwLock};

/// Resolves login credentials to a stored user record for [`AuthManager::attempt`].
///
/// Implement this on your app's user store (database, in-memory, etc.). Given the
/// submitted `credentials` (e.g. `{"email": ..., "password": ...}`), return the
/// matching user record **including its hashed password** so that `attempt` can
/// verify it, or `None` if no user matches the identifier. `attempt` never trusts
/// the submitted password directly — it always verifies it against the hash in the
/// record returned here.
pub trait UserProvider: Send + Sync {
    /// Look up the stored user record by its login identifier (not the password).
    fn retrieve_by_credentials(&self, credentials: &Value) -> Option<Value>;

    /// Look up a stored user record by its primary id. Used by the *verifying*
    /// [`AuthManager::login_using_id_verified`] path to confirm the id resolves to a
    /// real user before establishing the identity. The default implementation
    /// delegates to [`retrieve_by_credentials`](Self::retrieve_by_credentials) with
    /// `{"id": id}`; override it if your store keys users differently.
    fn retrieve_by_id(&self, id: u64) -> Option<Value> {
        self.retrieve_by_credentials(&serde_json::json!({ "id": id }))
    }

    /// Opt into login-time password changes using this policy.
    ///
    /// The verified old hash may use any supported algorithm. Implement
    /// `replace_password_hash` to persist a new hash atomically.
    fn rehash_with(&self) -> Option<PasswordHasher> {
        None
    }

    /// Replace the hash only if this account still has the expected credentials.
    /// Return false after a concurrent credential change. Applications may
    /// additionally check their account revision or eligibility in this operation.
    fn replace_password_hash(
        &self,
        _record: &Value,
        _expected: &str,
        _replacement: &str,
    ) -> Result<bool, String> {
        Err("Provider does not support password replacement".into())
    }

    /// Name of the field in the returned record holding the (hashed) password.
    fn password_field(&self) -> &str {
        "password"
    }
}

#[derive(Default)]
struct GuardState {
    user: Option<Value>,
    via_remember: bool,
    provider: Option<Arc<dyn UserProvider>>,
}

/// The mutable per-request authentication state.
#[derive(Default)]
struct AuthState {
    selected: Option<String>,
    guards: HashMap<String, GuardState>,
}

impl AuthState {
    fn guard_name(&self) -> &str {
        self.selected.as_deref().unwrap_or("web")
    }

    fn current_guard(&self) -> Option<&GuardState> {
        self.guards.get(self.guard_name())
    }

    fn current_guard_mut(&mut self) -> &mut GuardState {
        let guard = self.guard_name().to_owned();
        self.guards.entry(guard).or_default()
    }
}

tokio::task_local! {
    /// The per-request authentication state, established by [`with_auth_scope`].
    static AUTH_STATE: RefCell<AuthState>;
}

/// Application-wide providers, configured during startup by guard name.
static DEFAULT_PROVIDERS: Lazy<RwLock<HashMap<String, Arc<dyn UserProvider>>>> =
    Lazy::new(|| RwLock::new(HashMap::new()));

/// Run `f` against the active per-request auth state.
///
/// # Panics
///
/// Panics when called outside a [`with_auth_scope`] (i.e. when there is no
/// task-local auth scope established for the current request). Every Auth
/// facade method and Guard method that reads/writes per-request state goes
/// through this function, so calling them outside a scope always produces a
/// diagnostic panic rather than silently touching a process-global.
///
/// To call auth methods from non-request code (CLI, startup, tests) wrap the
/// block with [`with_auth_scope_sync`].
fn with_state<R>(f: impl FnOnce(&mut AuthState) -> R) -> R {
    let mut f = Some(f);
    let attempted = AUTH_STATE.try_with(|cell| (f.take().unwrap())(&mut cell.borrow_mut()));
    match attempted {
        Ok(r) => r,
        Err(_) => panic!(
            "Auth state accessed outside a with_auth_scope — \
             add the auth_scope / require_auth middleware to your router, \
             or wrap CLI / test code with `with_auth_scope_sync`"
        ),
    }
}

/// True if the current task is running inside a per-request auth scope established
/// by [`with_auth_scope`] (or by the [`crate::middleware::auth_scope`] /
/// [`crate::middleware::require_auth`] middlewares).
///
/// This is used by [`crate::facade::Auth::user`] to distinguish "no scope at all
/// (programming error — missing middleware)" from "scope present but no user logged
/// in (legitimate optional-auth route)".
pub fn in_auth_scope() -> bool {
    AUTH_STATE.try_with(|_| ()).is_ok()
}

/// Run an async request handler inside a fresh per-request auth scope, so its
/// login state cannot leak into other concurrent requests. This is what the
/// auth-scope middleware wraps each request in.
pub async fn with_auth_scope<F, R>(fut: F) -> R
where
    F: Future<Output = R>,
{
    AUTH_STATE
        .scope(RefCell::new(AuthState::default()), fut)
        .await
}

/// Expose an account already verified by trusted application middleware for
/// the duration of its downstream future. This does not write browser sessions.
///
/// # Panics
///
/// Panics if polled outside an auth scope.
pub async fn with_verified_auth_user<F, R>(user: Value, future: F) -> R
where
    F: Future<Output = R>,
{
    struct RestoreIdentity(String, Option<Value>, bool);

    impl Drop for RestoreIdentity {
        fn drop(&mut self) {
            let _ = AUTH_STATE.try_with(|cell| {
                let mut state = cell.borrow_mut();
                let guard = state.guards.entry(std::mem::take(&mut self.0)).or_default();
                guard.user = self.1.take();
                guard.via_remember = self.2;
            });
        }
    }

    let _restore = with_state(|state| {
        let name = state.guard_name().to_owned();
        let guard = state.current_guard_mut();
        RestoreIdentity(
            name,
            guard.user.replace(user),
            std::mem::take(&mut guard.via_remember),
        )
    });
    future.await
}

/// Synchronous variant of [`with_auth_scope`] for non-async contexts (tests, CLI).
pub fn with_auth_scope_sync<R>(f: impl FnOnce() -> R) -> R {
    AUTH_STATE.sync_scope(RefCell::new(AuthState::default()), f)
}

/// Authentication manager — a thin proxy over the active `AuthState` scope.
///
/// It carries no state itself; all reads/writes go to the per-request task-local
/// scope (or the process-global fallback outside a scope).
#[derive(Debug, Clone, Copy, Default)]
pub struct AuthManager;

impl AuthManager {
    /// Create a manager proxy. (State lives in the active scope, not in the proxy.)
    pub fn new() -> Self {
        AuthManager
    }

    /// Register the [`UserProvider`] used by [`attempt`](Self::attempt). Inside a
    /// request/test scope this sets the scope-local provider; at app startup (no
    /// scope) it sets the process-global default that every request inherits.
    pub fn set_provider(&self, provider: Arc<dyn UserProvider>) {
        let guard = if in_auth_scope() {
            self.guard_name()
        } else {
            "web".into()
        };
        self.set_provider_for(&guard, provider);
    }

    pub(crate) fn set_provider_for(&self, guard: &str, provider: Arc<dyn UserProvider>) {
        if in_auth_scope() {
            with_state(|s| s.guards.entry(guard.into()).or_default().provider = Some(provider));
        } else {
            DEFAULT_PROVIDERS
                .write()
                .unwrap()
                .insert(guard.into(), provider);
        }
    }

    /// The provider for the currently selected guard.
    fn active_provider(&self) -> Option<Arc<dyn UserProvider>> {
        with_state(|s| {
            s.current_guard()
                .and_then(|guard| guard.provider.clone())
                .or_else(|| {
                    DEFAULT_PROVIDERS
                        .read()
                        .unwrap()
                        .get(s.guard_name())
                        .cloned()
                })
        })
    }

    pub(crate) fn using_guard<T>(&self, guard: &str, run: impl FnOnce() -> T) -> T {
        struct RestoreSelection(Option<String>);
        impl Drop for RestoreSelection {
            fn drop(&mut self) {
                with_state(|state| state.selected = self.0.take());
            }
        }
        let _restore =
            RestoreSelection(with_state(|state| state.selected.replace(guard.to_owned())));
        run()
    }

    /// Check if a user is authenticated in the current scope.
    pub fn check(&self) -> bool {
        with_state(|s| s.current_guard().is_some_and(|guard| guard.user.is_some()))
    }

    /// Check if the current scope has no authenticated user.
    pub fn guest(&self) -> bool {
        !self.check()
    }

    /// Get the currently authenticated user.
    pub fn user<T: for<'de> Deserialize<'de>>(&self) -> Option<T> {
        with_state(|s| {
            s.current_guard()?
                .user
                .as_ref()
                .and_then(|user| serde_json::from_value(user.clone()).ok())
        })
    }

    /// Get the ID of the currently authenticated user.
    pub fn id(&self) -> Option<u64> {
        with_state(|s| {
            s.current_guard()?
                .user
                .as_ref()
                .and_then(|user| user.get("id").and_then(|id| id.as_u64()))
        })
    }

    /// Login a user into the current scope.
    pub fn login<T: Serialize>(&self, user: T) -> Result<(), String> {
        let user_json =
            serde_json::to_value(user).map_err(|e| format!("Failed to serialize user: {}", e))?;
        with_state(|s| {
            let guard = s.current_guard_mut();
            guard.user = Some(user_json);
            guard.via_remember = false;
        });
        Ok(())
    }

    /// Login a user with a remember-me flag.
    pub fn login_with_remember<T: Serialize>(&self, user: T, remember: bool) -> Result<(), String> {
        self.login(user)?;
        with_state(|s| s.current_guard_mut().via_remember = remember);
        Ok(())
    }

    /// **Verifying** login-by-id: only establishes the identity if `id` resolves to
    /// a real user via the active [`UserProvider`].
    ///
    /// Unlike the trusting facade `Auth::login_using_id` (which fabricates
    /// `{"id": id}` for any integer), this looks the user up through
    /// [`UserProvider::retrieve_by_id`] first. Returns `Ok(true)` and logs the user
    /// in (password field stripped) when the id matches a stored user; `Ok(false)`
    /// when no provider is configured or no user has that id — a phantom id is never
    /// authorized.
    pub fn login_using_id_verified(&self, id: u64, remember: bool) -> Result<bool, String> {
        let provider = match self.active_provider() {
            Some(p) => p,
            None => return Ok(false),
        };

        let record = match provider.retrieve_by_id(id) {
            Some(r) => r,
            None => return Ok(false),
        };

        // Never keep the password hash in the session state.
        let mut user = record;
        if let Some(obj) = user.as_object_mut() {
            obj.remove(provider.password_field());
        }
        with_state(|s| {
            let guard = s.current_guard_mut();
            guard.user = Some(user);
            guard.via_remember = remember;
        });
        Ok(true)
    }

    /// Logout the current scope's user.
    pub fn logout(&self) {
        with_state(|s| {
            let guard = s.current_guard_mut();
            guard.user = None;
            guard.via_remember = false;
        });
    }

    /// Attempt to authenticate with the given credentials.
    ///
    /// Looks the user up through the active [`UserProvider`] and verifies the
    /// submitted password against the stored hash (bcrypt/argon2 auto-detected). On
    /// success the user is logged into the current scope (password field stripped)
    /// and `true` is returned; on any mismatch `false`.
    ///
    /// **Fail-closed**: if no provider is configured, the user is not found, or the
    /// record has no usable password hash, authentication is denied. It never
    /// authenticates unverified input.
    pub fn attempt(&self, credentials: Value) -> Result<bool, String> {
        let provider = match self.active_provider() {
            Some(p) => p,
            None => return Ok(false),
        };

        let password = match credentials.get("password").and_then(Value::as_str) {
            Some(p) => p.to_string(),
            None => return Ok(false),
        };

        let record = match provider.retrieve_by_credentials(&credentials) {
            Some(r) => r,
            None => return Ok(false),
        };

        let hash = match record
            .get(provider.password_field())
            .and_then(Value::as_str)
        {
            Some(h) => h.to_string(),
            None => return Ok(false),
        };

        let upgrade = provider.rehash_with();
        let hasher = upgrade.as_ref().cloned().unwrap_or_default();
        let verified = hasher
            .verify(&password, &hash)
            .map_err(|error| format!("Password verification failed: {error}"))?;
        if !verified {
            return Ok(false);
        }
        if let Some(hasher) = upgrade {
            let needs_rehash = hasher
                .needs_rehash(&hash)
                .map_err(|error| format!("Password rehash policy failed: {error}"))?;
            if needs_rehash {
                let new_hash = hasher
                    .hash(&password)
                    .map_err(|error| format!("Password rehash failed: {error}"))?;
                if !provider.replace_password_hash(&record, &hash, &new_hash)? {
                    return Ok(false);
                }
            }
        }

        // Log the user in, but never keep the password hash in the session state.
        let mut user = record;
        if let Some(obj) = user.as_object_mut() {
            obj.remove(provider.password_field());
        }
        with_state(|s| {
            let guard = s.current_guard_mut();
            guard.user = Some(user);
            guard.via_remember = false;
        });
        Ok(true)
    }

    /// Whether the current user was authenticated via remember-me.
    pub fn via_remember(&self) -> bool {
        with_state(|s| s.current_guard().is_some_and(|guard| guard.via_remember))
    }

    /// The current guard name.
    pub fn guard_name(&self) -> String {
        with_state(|s| s.guard_name().to_owned())
    }

    /// Set the current guard.
    pub fn set_guard(&self, guard: String) {
        with_state(|s| s.selected = Some(guard));
    }

    /// Check if the current user has a specific role.
    pub fn has_role(&self, role: &str) -> bool {
        with_state(|s| {
            if let Some(user) = s.current_guard().and_then(|guard| guard.user.as_ref()) {
                if let Some(roles) = user.get("roles").and_then(|r| r.as_array()) {
                    return roles.iter().any(|r| r.as_str() == Some(role));
                }
            }
            false
        })
    }

    /// Check if the current user has any of the given roles.
    pub fn has_any_role(&self, roles: &[&str]) -> bool {
        roles.iter().any(|role| self.has_role(role))
    }

    /// Check if the current user has all of the given roles.
    pub fn has_all_roles(&self, roles: &[&str]) -> bool {
        roles.iter().all(|role| self.has_role(role))
    }
}

/// Accessor that preserves the historical `GLOBAL_AUTH.read()/.write().unwrap()`
/// call sites, now backed by the per-request scope instead of one shared instance.
pub struct GlobalAuth;

/// Global entry point for the auth manager proxy. `read()`/`write()` both hand out
/// an [`AuthManager`] proxy over the active scope (the names are kept only for
/// source compatibility; there is no lock to contend on).
pub static GLOBAL_AUTH: GlobalAuth = GlobalAuth;

impl GlobalAuth {
    /// Get a manager proxy (compatibility shim; never fails).
    pub fn read(&self) -> Result<AuthManager, std::convert::Infallible> {
        Ok(AuthManager)
    }

    /// Get a manager proxy (compatibility shim; never fails).
    pub fn write(&self) -> Result<AuthManager, std::convert::Infallible> {
        Ok(AuthManager)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test provider backing a single user with a real bcrypt-hashed password.
    struct TestProvider {
        email: String,
        password_hash: String,
    }

    impl UserProvider for TestProvider {
        fn retrieve_by_credentials(&self, credentials: &Value) -> Option<Value> {
            let email = credentials.get("email").and_then(Value::as_str)?;
            if email == self.email {
                Some(serde_json::json!({
                    "id": 1,
                    "email": self.email,
                    "name": "Real User",
                    "password": self.password_hash,
                }))
            } else {
                None
            }
        }
    }

    fn test_provider() -> Arc<dyn UserProvider> {
        let hash = PasswordHasher::bcrypt(4).unwrap().hash("secret").unwrap();
        Arc::new(TestProvider {
            email: "test@example.com".to_string(),
            password_hash: hash,
        })
    }

    #[test]
    fn successful_authentication_upgrades_password_hash_when_provider_opts_in() {
        struct UpgradingProvider(std::sync::Mutex<String>);

        impl UserProvider for UpgradingProvider {
            fn retrieve_by_credentials(&self, _: &Value) -> Option<Value> {
                Some(serde_json::json!({"id": 1, "password": &*self.0.lock().unwrap()}))
            }

            fn rehash_with(&self) -> Option<PasswordHasher> {
                Some(PasswordHasher::argon2id(64, 1, 1).unwrap())
            }

            fn replace_password_hash(
                &self,
                _: &Value,
                expected: &str,
                replacement: &str,
            ) -> Result<bool, String> {
                let mut hash = self.0.lock().unwrap();
                if *hash != expected {
                    return Ok(false);
                }
                *hash = replacement.into();
                Ok(true)
            }
        }

        with_auth_scope_sync(|| {
            let old = PasswordHasher::bcrypt(4).unwrap().hash("fixture").unwrap();
            let provider = Arc::new(UpgradingProvider(std::sync::Mutex::new(old.clone())));
            let manager = AuthManager;
            manager.set_provider(provider.clone());
            assert!(!manager
                .attempt(serde_json::json!({"password": "wrong"}))
                .unwrap());
            assert_eq!(*provider.0.lock().unwrap(), old);
            assert!(manager
                .attempt(serde_json::json!({"password": "fixture"}))
                .unwrap());
            let new = provider.0.lock().unwrap().clone();
            assert!(!provider.rehash_with().unwrap().needs_rehash(&new).unwrap());
            assert!(manager.user::<Value>().unwrap().get("password").is_none());
        });
    }

    #[test]
    fn test_attempt_fails_closed_without_provider() {
        with_auth_scope_sync(|| {
            let m = AuthManager;
            let credentials =
                serde_json::json!({"email": "test@example.com", "password": "secret"});
            assert!(!m.attempt(credentials).unwrap());
            assert!(!m.check());
        });
    }

    #[test]
    fn test_attempt_succeeds_with_correct_password() {
        with_auth_scope_sync(|| {
            let m = AuthManager;
            m.set_provider(test_provider()); // scope-local (we're in a scope)
            let credentials =
                serde_json::json!({"email": "test@example.com", "password": "secret"});
            assert!(m.attempt(credentials).unwrap());
            assert!(m.check());
            // Password hash must never be exposed in the session state.
            assert!(m.user::<Value>().unwrap().get("password").is_none());
        });
    }

    #[test]
    fn test_attempt_rejects_wrong_password_and_unknown_user() {
        with_auth_scope_sync(|| {
            let m = AuthManager;
            m.set_provider(test_provider());
            assert!(!m
                .attempt(serde_json::json!({"email": "test@example.com", "password": "nope"}))
                .unwrap());
            assert!(!m
                .attempt(serde_json::json!({"email": "ghost@example.com", "password": "secret"}))
                .unwrap());
            assert!(!m.check());
        });
    }

    /// Provider that only knows a single user with id 1 (id-keyed lookup).
    struct IdProvider;
    impl UserProvider for IdProvider {
        fn retrieve_by_credentials(&self, _credentials: &Value) -> Option<Value> {
            None
        }
        fn retrieve_by_id(&self, id: u64) -> Option<Value> {
            if id == 1 {
                Some(serde_json::json!({
                    "id": 1,
                    "name": "Real User",
                    "password": "irrelevant-hash",
                }))
            } else {
                None
            }
        }
    }

    #[test]
    fn test_login_using_id_verified_rejects_phantom_and_accepts_real() {
        // A5 regression: the verifying path must reject an id for a non-existent
        // user while accepting a real one — no phantom authorization.
        with_auth_scope_sync(|| {
            let m = AuthManager;
            m.set_provider(Arc::new(IdProvider));

            // Phantom id -> rejected, no session established.
            assert!(!m.login_using_id_verified(999, false).unwrap());
            assert!(!m.check());

            // Real id -> accepted, logged in, password stripped.
            assert!(m.login_using_id_verified(1, true).unwrap());
            assert!(m.check());
            assert_eq!(m.id(), Some(1));
            assert!(m.via_remember());
            assert!(m.user::<Value>().unwrap().get("password").is_none());
        });
    }

    #[test]
    fn test_login_using_id_verified_fails_closed_without_provider() {
        with_auth_scope_sync(|| {
            let m = AuthManager;
            // No provider configured -> even a plausible id is not authorized.
            assert!(!m.login_using_id_verified(1, false).unwrap());
            assert!(!m.check());
        });
    }

    #[test]
    fn test_guard_name_default_and_set() {
        with_auth_scope_sync(|| {
            let m = AuthManager;
            assert_eq!(m.guard_name(), "web");
            m.set_guard("api".to_string());
            assert_eq!(m.guard_name(), "api");
        });
    }

    #[tokio::test]
    async fn test_login_state_is_isolated_between_concurrent_scopes() {
        // Two concurrent request scopes must not see each other's user.
        let a = with_auth_scope(async {
            let m = AuthManager;
            m.login(serde_json::json!({"id": 1, "name": "Alice"}))
                .unwrap();
            // yield so the other task interleaves while we're "logged in"
            tokio::task::yield_now().await;
            (m.check(), m.id())
        });
        let b = with_auth_scope(async {
            let m = AuthManager;
            tokio::task::yield_now().await;
            // b never logged in -> must be a guest despite a's concurrent login
            (m.check(), m.id())
        });
        let ((a_check, a_id), (b_check, b_id)) = tokio::join!(a, b);
        assert!(a_check && a_id == Some(1), "scope A keeps its own user");
        assert!(
            !b_check && b_id.is_none(),
            "scope B is NOT authenticated by A's login"
        );
    }
}
