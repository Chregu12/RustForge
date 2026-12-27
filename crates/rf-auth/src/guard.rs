//! Authentication guard support

use crate::auth_manager::{AuthManager, UserProvider};
use serde::Serialize;
use serde_json::Value;
use std::sync::Arc;

/// Authentication guard for multi-guard authentication.
///
/// Guards allow you to use different authentication strategies
/// (e.g., "web" for sessions, "api" for tokens).
///
/// # Examples
///
/// ```ignore
/// use rf_auth::{Auth, auth_manager::with_auth_scope_sync};
///
/// with_auth_scope_sync(|| {
///     // Get a specific guard
///     let api_guard = Auth::guard("api");
///
///     // Check authentication on this guard
///     if api_guard.check() {
///         println!("Authenticated on API guard");
///     }
/// });
/// ```
pub struct Guard {
    name: String,
}

impl Guard {
    /// Create a new guard
    pub fn new(name: impl Into<String>) -> Self {
        Self { name: name.into() }
    }

    /// Get the guard name
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Configure a provider for this guard in the application or active request.
    pub fn set_provider(&self, provider: Arc<dyn UserProvider>) {
        AuthManager.set_provider_for(&self.name, provider);
    }

    /// Check if authenticated on this guard
    pub fn check(&self) -> bool {
        AuthManager.using_guard(&self.name, || AuthManager.check())
    }

    /// Check if guest on this guard
    pub fn guest(&self) -> bool {
        AuthManager.using_guard(&self.name, || AuthManager.guest())
    }

    /// Get the user for this guard
    pub fn user<T: for<'de> serde::Deserialize<'de>>(&self) -> Option<T> {
        AuthManager.using_guard(&self.name, || AuthManager.user())
    }

    /// Get the user ID for this guard
    pub fn id(&self) -> Option<u64> {
        AuthManager.using_guard(&self.name, || AuthManager.id())
    }

    /// Login a user on this guard
    pub fn login<T: Serialize>(&self, user: T) -> Result<(), String> {
        AuthManager.using_guard(&self.name, || AuthManager.login(user))
    }

    /// Logout on this guard
    pub fn logout(&self) {
        AuthManager.using_guard(&self.name, || AuthManager.logout());
    }

    /// Attempt login on this guard
    pub fn attempt(&self, credentials: Value) -> Result<bool, String> {
        AuthManager.using_guard(&self.name, || AuthManager.attempt(credentials))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth_manager::with_auth_scope_sync;

    #[test]
    fn test_guard_creation() {
        let guard = Guard::new("api");
        assert_eq!(guard.name(), "api");
    }

    #[test]
    fn test_guard_check() {
        // Guard methods require a per-request auth scope — same as Auth facade.
        with_auth_scope_sync(|| {
            let guard = Guard::new("web");
            // Initially not authenticated
            assert!(!guard.check());
            assert!(guard.guest());
        });
    }
    #[test]
    fn each_guard_has_its_own_identity_and_provider() {
        struct Provider;
        impl UserProvider for Provider {
            fn retrieve_by_credentials(&self, _: &Value) -> Option<Value> {
                Some(serde_json::json!({
                    "id": 2,
                    "password": crate::PasswordHasher::bcrypt(4).unwrap().hash("example").unwrap(),
                }))
            }
        }
        with_auth_scope_sync(|| {
            let web = Guard::new("web");
            let api = Guard::new("api");
            api.set_provider(Arc::new(Provider));
            let credentials = serde_json::json!({"password": "example"});
            assert!(!web.attempt(credentials.clone()).unwrap());
            assert!(api.attempt(credentials).unwrap());
            assert_eq!(api.id(), Some(2));
            assert!(!AuthManager.check());
            web.login(serde_json::json!({"id": 1})).unwrap();
            assert_eq!(AuthManager.id(), Some(1));
            assert_eq!(AuthManager.guard_name(), "web");
            api.logout();
            assert!(api.guest());
            assert_eq!(web.id(), Some(1));
        });
    }
}
