//! Enhanced Gates - Simple Permission Checks with Callbacks
//!
//! Gates provide a simple, closure-based approach to authorization.
//! They're perfect for simple permission checks that don't need a full policy.

use crate::{AuthorizationResult, Decision};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// A gate callback function that takes a user and ability name
pub type GateCallback<U> = Arc<dyn Fn(&U, &str) -> bool + Send + Sync>;

type Decide<U> = Arc<dyn Fn(&U, &str) -> Option<Decision> + Send + Sync>;
type After<U> = Arc<dyn Fn(&U, &str, Option<Decision>) -> Option<Decision> + Send + Sync>;

enum Rule<U> {
    Boolean(GateCallback<U>),
    Decision(Decide<U>),
}

impl<U> Clone for Rule<U> {
    fn clone(&self) -> Self {
        match self {
            Self::Boolean(check) => Self::Boolean(Arc::clone(check)),
            Self::Decision(check) => Self::Decision(Arc::clone(check)),
        }
    }
}

struct GateConfig<U> {
    rules: HashMap<String, Rule<U>>,
    before: Vec<Decide<U>>,
    after: Vec<After<U>>,
}

/// Gate manager for simple permission checks
///
/// # Example
///
/// ```rust
/// use rf_authorization::gates::{Gate, GateCallback};
/// use std::sync::Arc;
///
/// #[derive(Clone)]
/// struct User {
///     id: i64,
///     is_admin: bool,
///     permissions: Vec<String>,
/// }
///
/// impl User {
///     fn has_permission(&self, permission: &str) -> bool {
///         self.permissions.contains(&permission.to_string())
///     }
/// }
///
/// let mut gate = Gate::new();
///
/// // Define a simple gate
/// gate.define("create-post", Arc::new(|user: &User, _| {
///     user.is_admin || user.has_permission("create-post")
/// }));
///
/// gate.define("delete-post", Arc::new(|user: &User, _| {
///     user.is_admin
/// }));
///
/// let admin_user = User {
///     id: 1,
///     is_admin: true,
///     permissions: vec![],
/// };
///
/// let regular_user = User {
///     id: 2,
///     is_admin: false,
///     permissions: vec!["create-post".to_string()],
/// };
///
/// // Check permissions
/// assert!(gate.allows(&admin_user, "create-post"));
/// assert!(gate.allows(&admin_user, "delete-post"));
/// assert!(gate.allows(&regular_user, "create-post"));
/// assert!(gate.denies(&regular_user, "delete-post"));
///
/// // Or throw error
/// assert!(gate.authorize(&admin_user, "delete-post").is_ok());
/// assert!(gate.authorize(&regular_user, "delete-post").is_err());
/// ```
pub struct Gate<U> {
    config: Arc<Mutex<GateConfig<U>>>,
}

impl<U> Gate<U> {
    /// Create a new Gate instance
    pub fn new() -> Self {
        Self {
            config: Arc::new(Mutex::new(GateConfig {
                rules: HashMap::new(),
                before: Vec::new(),
                after: Vec::new(),
            })),
        }
    }

    /// Define a new gate ability
    ///
    /// # Arguments
    ///
    /// * `ability` - The name of the ability (e.g., "create-post")
    /// * `callback` - A function that takes a user and ability name, returns bool
    ///
    /// # Example
    ///
    /// ```rust
    /// # use rf_authorization::gates::Gate;
    /// # use std::sync::Arc;
    /// # struct User { is_admin: bool }
    /// let mut gate = Gate::new();
    ///
    /// gate.define("edit-settings", Arc::new(|user: &User, _| {
    ///     user.is_admin
    /// }));
    /// ```
    pub fn define(&mut self, ability: impl Into<String>, callback: GateCallback<U>) {
        self.config
            .lock()
            .unwrap()
            .rules
            .insert(ability.into(), Rule::Boolean(callback));
    }

    /// Register an ability that can return a rich outcome or defer to after hooks.
    pub fn define_decision(
        &mut self,
        ability: impl Into<String>,
        check: impl Fn(&U, &str) -> Option<Decision> + Send + Sync + 'static,
    ) {
        self.config
            .lock()
            .unwrap()
            .rules
            .insert(ability.into(), Rule::Decision(Arc::new(check)));
    }

    /// Register a hook that can decide a configured ability before its rule runs.
    pub fn before(&mut self, hook: impl Fn(&U, &str) -> Option<Decision> + Send + Sync + 'static) {
        self.config.lock().unwrap().before.push(Arc::new(hook));
    }

    /// Observe a decision and supply a fallback when it is still undecided.
    pub fn after(
        &mut self,
        hook: impl Fn(&U, &str, Option<Decision>) -> Option<Decision> + Send + Sync + 'static,
    ) {
        self.config.lock().unwrap().after.push(Arc::new(hook));
    }

    /// Check if a user is allowed to perform an ability
    ///
    /// Returns `true` if allowed, `false` if denied or ability not found.
    ///
    /// # Example
    ///
    /// ```rust
    /// # use rf_authorization::gates::Gate;
    /// # use std::sync::Arc;
    /// # struct User { is_admin: bool }
    /// # let mut gate = Gate::new();
    /// # gate.define("create-post", Arc::new(|u: &User, _| u.is_admin));
    /// # let user = User { is_admin: true };
    /// if gate.allows(&user, "create-post") {
    ///     // User can create post
    /// }
    /// ```
    pub fn allows(&self, user: &U, ability: &str) -> bool {
        self.inspect(user, ability).is_allowed()
    }

    /// Resolve a configured ability. An unregistered ability is denied.
    pub fn inspect(&self, user: &U, ability: &str) -> Decision {
        let Ok(config) = self.config.lock() else {
            return Decision::Deny;
        };
        let Some(rule) = config.rules.get(ability).cloned() else {
            return Decision::Deny;
        };
        let (before, after) = (config.before.clone(), config.after.clone());
        drop(config);

        let mut result =
            before
                .iter()
                .find_map(|hook| hook(user, ability))
                .or_else(|| match rule {
                    Rule::Boolean(check) => Some(check(user, ability).into()),
                    Rule::Decision(check) => check(user, ability),
                });
        for hook in after {
            let fallback = hook(user, ability, result);
            result = result.or(fallback);
        }
        result.unwrap_or(Decision::Deny)
    }

    /// Check if a user is denied from performing an ability
    ///
    /// Returns `true` if denied, `false` if allowed.
    ///
    /// # Example
    ///
    /// ```rust
    /// # use rf_authorization::gates::Gate;
    /// # use std::sync::Arc;
    /// # struct User { is_admin: bool }
    /// # let mut gate = Gate::new();
    /// # gate.define("delete-user", Arc::new(|u: &User, _| u.is_admin));
    /// # let user = User { is_admin: false };
    /// if gate.denies(&user, "delete-user") {
    ///     // User cannot delete
    /// }
    /// ```
    pub fn denies(&self, user: &U, ability: &str) -> bool {
        !self.allows(user, ability)
    }

    /// Authorize a user or return an error
    ///
    /// # Errors
    ///
    /// Returns `AuthorizationError::Forbidden` if the user is not authorized.
    ///
    /// # Example
    ///
    /// ```rust
    /// # use rf_authorization::gates::Gate;
    /// # use std::sync::Arc;
    /// # struct User { is_admin: bool }
    /// # let mut gate = Gate::new();
    /// # gate.define("delete-post", Arc::new(|u: &User, _| u.is_admin));
    /// # let user = User { is_admin: true };
    /// gate.authorize(&user, "delete-post")?;
    /// // If we get here, user is authorized
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn authorize(&self, user: &U, ability: &str) -> AuthorizationResult<()> {
        self.inspect(user, ability).authorize(ability)
    }

    /// Check if an ability is defined.
    pub fn has(&self, ability: &str) -> bool {
        self.config
            .lock()
            .is_ok_and(|config| config.rules.contains_key(ability))
    }

    /// Remove an ability.
    pub fn forget(&mut self, ability: &str) {
        self.config.lock().unwrap().rules.remove(ability);
    }

    /// Get all defined ability names.
    pub fn all(&self) -> Vec<String> {
        self.config.lock().unwrap().rules.keys().cloned().collect()
    }

    /// Define multiple boolean abilities at once.
    pub fn define_many(&mut self, definitions: Vec<(&str, GateCallback<U>)>) {
        let mut config = self.config.lock().unwrap();
        config.rules.extend(
            definitions
                .into_iter()
                .map(|(name, callback)| (name.to_owned(), Rule::Boolean(callback))),
        );
    }

    /// Check multiple abilities (user must have ALL)
    pub fn allows_all(&self, user: &U, abilities: &[&str]) -> bool {
        abilities.iter().all(|ability| self.allows(user, ability))
    }

    /// Check multiple abilities (user must have ANY)
    pub fn allows_any(&self, user: &U, abilities: &[&str]) -> bool {
        abilities.iter().any(|ability| self.allows(user, ability))
    }
}

impl<U> Default for Gate<U> {
    fn default() -> Self {
        Self::new()
    }
}

impl<U> Clone for Gate<U> {
    fn clone(&self) -> Self {
        Self {
            config: Arc::clone(&self.config),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone)]
    struct TestUser {
        id: u64,
        is_admin: bool,
        permissions: Vec<String>,
    }

    impl TestUser {
        fn has_permission(&self, permission: &str) -> bool {
            self.permissions.contains(&permission.to_string())
        }
    }

    #[test]
    fn test_gate_allows() {
        let mut gate = Gate::new();
        gate.define("create-post", Arc::new(|user: &TestUser, _| user.is_admin));

        let admin = TestUser {
            id: 1,
            is_admin: true,
            permissions: vec![],
        };
        let regular = TestUser {
            id: 2,
            is_admin: false,
            permissions: vec![],
        };

        assert!(gate.allows(&admin, "create-post"));
        assert!(!gate.allows(&regular, "create-post"));
    }

    #[test]
    fn test_gate_denies() {
        let mut gate = Gate::new();
        gate.define("delete-post", Arc::new(|user: &TestUser, _| user.is_admin));

        let regular = TestUser {
            id: 2,
            is_admin: false,
            permissions: vec![],
        };

        assert!(gate.denies(&regular, "delete-post"));
    }

    #[test]
    fn test_gate_authorize() {
        let mut gate = Gate::new();
        gate.define(
            "view-dashboard",
            Arc::new(|user: &TestUser, _| user.has_permission("view-dashboard")),
        );

        let user_with_permission = TestUser {
            id: 2,
            is_admin: false,
            permissions: vec!["view-dashboard".to_string()],
        };
        let user_without_permission = TestUser {
            id: 3,
            is_admin: false,
            permissions: vec![],
        };

        assert!(gate
            .authorize(&user_with_permission, "view-dashboard")
            .is_ok());
        assert!(gate
            .authorize(&user_without_permission, "view-dashboard")
            .is_err());
    }

    #[test]
    fn test_gate_default_deny() {
        let gate: Gate<TestUser> = Gate::new();

        let user = TestUser {
            id: 2,
            is_admin: true,
            permissions: vec![],
        };

        // Non-existent ability should deny by default
        assert!(!gate.allows(&user, "undefined-ability"));
        assert!(gate.denies(&user, "undefined-ability"));
    }

    #[test]
    fn test_gate_has() {
        let mut gate = Gate::new();
        gate.define("test-ability", Arc::new(|_: &TestUser, _| true));

        assert!(gate.has("test-ability"));
        assert!(!gate.has("non-existent"));
    }

    #[test]
    fn test_gate_forget() {
        let mut gate = Gate::new();
        gate.define("temporary", Arc::new(|_: &TestUser, _| true));

        assert!(gate.has("temporary"));
        gate.forget("temporary");
        assert!(!gate.has("temporary"));
    }

    #[test]
    fn test_gate_all() {
        let mut gate = Gate::new();
        gate.define("ability1", Arc::new(|_: &TestUser, _| true));
        gate.define("ability2", Arc::new(|_: &TestUser, _| true));

        let abilities = gate.all();
        assert!(abilities.len() >= 2);
        assert!(abilities.contains(&"ability1".to_string()));
        assert!(abilities.contains(&"ability2".to_string()));
    }

    #[test]
    fn test_gate_define_many() {
        let mut gate = Gate::new();

        gate.define_many(vec![
            ("ability1", Arc::new(|_: &TestUser, _| true)),
            ("ability2", Arc::new(|_: &TestUser, _| false)),
        ]);

        assert!(gate.has("ability1"));
        assert!(gate.has("ability2"));
    }

    #[test]
    fn test_gate_allows_all() {
        let mut gate = Gate::new();
        gate.define(
            "read",
            Arc::new(|user: &TestUser, _| user.has_permission("read")),
        );
        gate.define(
            "write",
            Arc::new(|user: &TestUser, _| user.has_permission("write")),
        );

        let user_with_all = TestUser {
            id: 1,
            is_admin: false,
            permissions: vec!["read".to_string(), "write".to_string()],
        };
        let user_with_one = TestUser {
            id: 2,
            is_admin: false,
            permissions: vec!["read".to_string()],
        };

        assert!(gate.allows_all(&user_with_all, &["read", "write"]));
        assert!(!gate.allows_all(&user_with_one, &["read", "write"]));
    }

    #[test]
    fn test_gate_allows_any() {
        let mut gate = Gate::new();
        gate.define(
            "read",
            Arc::new(|user: &TestUser, _| user.has_permission("read")),
        );
        gate.define(
            "write",
            Arc::new(|user: &TestUser, _| user.has_permission("write")),
        );

        let user_with_one = TestUser {
            id: 2,
            is_admin: false,
            permissions: vec!["read".to_string()],
        };
        let user_with_none = TestUser {
            id: 3,
            is_admin: false,
            permissions: vec![],
        };

        assert!(gate.allows_any(&user_with_one, &["read", "write"]));
        assert!(!gate.allows_any(&user_with_none, &["read", "write"]));
    }

    #[test]
    fn test_gate_clone() {
        let mut gate = Gate::new();
        let owner = TestUser {
            id: 1,
            is_admin: false,
            permissions: vec![],
        };
        let other = TestUser {
            id: 2,
            ..owner.clone()
        };
        let owner_id = owner.id;
        gate.define(
            "edit",
            Arc::new(move |user: &TestUser, _| user.id == owner_id),
        );

        let cloned = gate.clone();
        assert!(cloned.has("edit"));
        assert!(cloned.allows(&owner, "edit"));
        assert!(cloned.denies(&other, "edit"));
    }

    #[test]
    fn test_gate_with_ability_parameter() {
        let mut gate = Gate::new();

        // Callback that uses the ability parameter
        gate.define(
            "dynamic",
            Arc::new(|user: &TestUser, ability: &str| user.has_permission(ability)),
        );

        let user = TestUser {
            id: 2,
            is_admin: false,
            permissions: vec!["dynamic".to_string()],
        };

        assert!(gate.allows(&user, "dynamic"));
    }
}
