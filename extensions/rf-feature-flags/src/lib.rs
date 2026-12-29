//! Feature Flags for RustForge
//!
//! This crate provides dynamic feature toggling and A/B testing.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{collections::HashMap, sync::Arc};
use thiserror::Error;
use tokio::sync::RwLock;

mod facade;
pub use facade::Feature;
mod resolver;
pub use resolver::FeatureResolver;
#[doc(hidden)]
pub use resolver::Registration;
#[doc(hidden)]
pub use {async_trait::async_trait as resolver_trait, inventory};

mod view;
pub use view::{FeatureViewEntry, FeatureViewSnapshot};

#[cfg(any(feature = "storage-sqlite", feature = "storage-postgres"))]
mod sql_storage;

#[cfg(feature = "storage-postgres")]
pub use sql_storage::PostgresFlagStorage;
#[cfg(feature = "storage-sqlite")]
pub use sql_storage::SqliteFlagStorage;

/// Feature flag errors
#[derive(Debug, Error)]
pub enum FeatureFlagError {
    #[error("Flag not found: {0}")]
    FlagNotFound(String),

    #[error("Storage error: {0}")]
    StorageError(String),

    #[error("Invalid percentage: {0}")]
    InvalidPercentage(f64),
    #[error("Invalid feature definition: {0}")]
    Definition(String),
}

pub type FeatureFlagResult<T> = Result<T, FeatureFlagError>;

/// Feature flag configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlagConfig {
    /// Flag name
    pub name: String,

    /// Is the flag enabled for all users
    pub enabled: bool,

    /// Percentage rollout (0.0 to 100.0)
    pub percentage: Option<f64>,

    /// Specific user IDs that have access
    pub user_ids: Vec<String>,

    /// Specific user groups that have access
    pub groups: Vec<String>,
}

impl FlagConfig {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            enabled: false,
            percentage: None,
            user_ids: Vec::new(),
            groups: Vec::new(),
        }
    }

    pub fn enable(mut self) -> Self {
        self.enabled = true;
        self
    }

    pub fn disable(mut self) -> Self {
        self.enabled = false;
        self
    }

    pub fn percentage(mut self, percentage: f64) -> Self {
        self.percentage = Some(percentage);
        self
    }

    pub fn for_users(mut self, user_ids: Vec<String>) -> Self {
        self.user_ids = user_ids;
        self
    }

    pub fn for_groups(mut self, groups: Vec<String>) -> Self {
        self.groups = groups;
        self
    }

    fn validate(&self) -> FeatureFlagResult<()> {
        self.percentage.map_or(Ok(()), validate_percentage)
    }

    fn includes_in_rollout(&self, flag: &str, identity: &str) -> bool {
        self.percentage
            .is_some_and(|percentage| in_rollout(flag, identity, percentage))
    }
}

fn validate_percentage(percentage: f64) -> FeatureFlagResult<()> {
    if (0.0..=100.0).contains(&percentage) {
        Ok(())
    } else {
        Err(FeatureFlagError::InvalidPercentage(percentage))
    }
}

fn in_rollout(flag: &str, identity: &str, percentage: f64) -> bool {
    if percentage == 0.0 {
        return false;
    }
    if percentage == 100.0 {
        return true;
    }

    // Versioned byte encoding avoids ambiguity even when identifiers include separators.
    let mut hash = Sha256::new();
    hash.update(b"rustforge:flag-rollout:v1\0");
    hash.update((flag.len() as u64).to_be_bytes());
    hash.update(flag.as_bytes());
    hash.update(identity.as_bytes());
    let digest = hash.finalize();

    // A 53-bit bucket is exactly representable as f64. The cutoff is monotonic
    // and supports fractional percentages without rounding to whole buckets.
    let bucket = u64::from_be_bytes(digest[..8].try_into().expect("SHA-256 prefix")) >> 11;
    (bucket as f64) < percentage / 100.0 * (1_u64 << 53) as f64
}

/// An exact scope for a rich feature value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FlagScope<'a> {
    Global,
    User(&'a str),
    Group(&'a str),
}

impl<'a> FlagScope<'a> {
    fn parts(self) -> (i32, &'a str) {
        match self {
            Self::Global => (0, ""),
            Self::User(user) => (1, user),
            Self::Group(group) => (2, group),
        }
    }
}

fn unsupported_values() -> FeatureFlagError {
    FeatureFlagError::StorageError("This flag storage does not support rich values".into())
}

fn is_active(value: Option<&Value>) -> bool {
    value.is_some_and(|value| *value != Value::Bool(false))
}

#[derive(Clone, Copy)]
enum Targeting {
    Scope,
    Percentage,
}

fn evaluate(config: &FlagConfig, flag: &str, scope: FlagScope<'_>, targeting: Targeting) -> bool {
    config.enabled
        || match scope {
            FlagScope::Global => false,
            FlagScope::User(user) => {
                (matches!(targeting, Targeting::Scope)
                    && config.user_ids.iter().any(|id| id == user))
                    || config.includes_in_rollout(flag, user)
            }
            FlagScope::Group(group) => config.groups.iter().any(|name| name == group),
        }
}

/// A change to one flag setting. Other settings are preserved.
#[derive(Debug, Clone)]
pub enum FlagUpdate {
    DisableGlobal,
    SetPercentage(f64),
    ReplaceUsers(Vec<String>),
    ReplaceGroups(Vec<String>),
}

impl FlagUpdate {
    fn validate(&self) -> FeatureFlagResult<()> {
        if let Self::SetPercentage(percentage) = self {
            validate_percentage(*percentage)?;
        }
        Ok(())
    }

    fn apply(self, config: &mut FlagConfig) {
        match self {
            Self::DisableGlobal => config.enabled = false,
            Self::SetPercentage(percentage) => config.percentage = Some(percentage),
            Self::ReplaceUsers(users) => config.user_ids = users,
            Self::ReplaceGroups(groups) => config.groups = groups,
        }
    }
}

/// Feature flag storage trait
#[async_trait]
pub trait FlagStorage: Send + Sync {
    /// Get a flag configuration
    async fn get(&self, name: &str) -> FeatureFlagResult<Option<FlagConfig>>;

    /// Set a flag configuration
    async fn set(&self, config: FlagConfig) -> FeatureFlagResult<()>;

    /// Apply one change, creating a disabled flag with defaults if absent.
    ///
    /// Built-in stores apply this atomically. The default implementation keeps
    /// existing custom stores compatible. Override it for concurrent writes to
    /// a store shared by multiple workers.
    async fn update(&self, name: &str, change: FlagUpdate) -> FeatureFlagResult<()> {
        change.validate()?;
        let mut flag = self
            .get(name)
            .await?
            .unwrap_or_else(|| FlagConfig::new(name));
        change.apply(&mut flag);
        flag.validate()?;
        self.set(flag).await
    }

    /// Read the exact-or-global override or the existing boolean configuration.
    ///
    /// Built-in stores read both from one snapshot. Custom stores can keep
    /// their original boolean API or override this to support rich reads.
    async fn evaluation(
        &self,
        name: &str,
        _scope: FlagScope<'_>,
    ) -> FeatureFlagResult<(Option<Value>, Option<FlagConfig>)> {
        Ok((None, self.get(name).await?))
    }

    /// Write one exact scoped value. A JSON null represents a stored value.
    async fn set_value(
        &self,
        _name: &str,
        _scope: FlagScope<'_>,
        _value: Value,
    ) -> FeatureFlagResult<()> {
        Err(unsupported_values())
    }

    /// Read just this identity. A resolver's global result must not become a
    /// fallback for unrelated users or groups.
    async fn assignment(
        &self,
        _name: &str,
        _scope: FlagScope<'_>,
    ) -> FeatureFlagResult<Option<Value>> {
        Err(unsupported_values())
    }

    /// Atomically establish one exact scoped value, or return the value already present.
    async fn resolve_value(
        &self,
        _name: &str,
        _scope: FlagScope<'_>,
        _initial: Value,
    ) -> FeatureFlagResult<Value> {
        Err(unsupported_values())
    }

    /// Remove one exact scoped value, revealing any fallback.
    async fn forget_value(&self, _name: &str, _scope: FlagScope<'_>) -> FeatureFlagResult<()> {
        Err(unsupported_values())
    }

    /// Set the legacy global switch and clear its rich override.
    ///
    /// Enable replaces the rule with a globally enabled rule. Disable
    /// preserves targeting. Implement atomically with rich-value writes.
    async fn set_global_switch(&self, name: &str, enabled: bool) -> FeatureFlagResult<()> {
        if enabled {
            self.set(FlagConfig::new(name).enable()).await
        } else {
            self.update(name, FlagUpdate::DisableGlobal).await
        }
    }

    /// Delete a flag
    async fn delete(&self, name: &str) -> FeatureFlagResult<()>;

    /// List all flags
    async fn list(&self) -> FeatureFlagResult<Vec<FlagConfig>>;

    /// Include names defined only by a scoped value when the store supports it.
    async fn names(&self) -> FeatureFlagResult<Vec<String>> {
        Ok(self
            .list()
            .await?
            .into_iter()
            .map(|flag| flag.name)
            .collect())
    }

    /// Apply a rich value to all assignments already stored for this feature.
    async fn update_assignments(&self, _name: &str, _value: Value) -> FeatureFlagResult<u64> {
        Err(unsupported_values())
    }
}

type ScopeValues = HashMap<(i32, String), Value>;

#[derive(Default)]
struct MemoryState {
    flags: HashMap<String, FlagConfig>,
    values: HashMap<String, ScopeValues>,
}

/// In-memory flag storage
pub struct MemoryStorage {
    state: RwLock<MemoryState>,
}

impl MemoryStorage {
    pub fn new() -> Self {
        Self {
            state: RwLock::new(MemoryState::default()),
        }
    }
}

impl Default for MemoryStorage {
    fn default() -> Self {
        Self::new()
    }
}

fn memory_override(state: &MemoryState, name: &str, scope: FlagScope<'_>) -> Option<Value> {
    let (kind, key) = scope.parts();
    let values = state.values.get(name)?;
    values
        .get(&(kind, key.to_owned()))
        .or_else(|| values.get(&(0, String::new())))
        .cloned()
}

#[async_trait]
impl FlagStorage for MemoryStorage {
    async fn assignment(
        &self,
        name: &str,
        scope: FlagScope<'_>,
    ) -> FeatureFlagResult<Option<Value>> {
        let (kind, id) = scope.parts();
        Ok(self
            .state
            .read()
            .await
            .values
            .get(name)
            .and_then(|values| values.get(&(kind, id.to_owned())))
            .cloned())
    }

    async fn names(&self) -> FeatureFlagResult<Vec<String>> {
        let state = self.state.read().await;
        Ok(state
            .flags
            .keys()
            .chain(state.values.keys())
            .cloned()
            .collect())
    }

    async fn update_assignments(&self, name: &str, value: Value) -> FeatureFlagResult<u64> {
        let mut state = self.state.write().await;
        let Some(assigned) = state.values.get_mut(name) else {
            return Ok(0);
        };
        for existing in assigned.values_mut() {
            existing.clone_from(&value);
        }
        Ok(assigned.len() as u64)
    }

    async fn get(&self, name: &str) -> FeatureFlagResult<Option<FlagConfig>> {
        Ok(self.state.read().await.flags.get(name).cloned())
    }

    async fn set(&self, config: FlagConfig) -> FeatureFlagResult<()> {
        config.validate()?;
        self.state
            .write()
            .await
            .flags
            .insert(config.name.clone(), config);
        Ok(())
    }

    async fn update(&self, name: &str, change: FlagUpdate) -> FeatureFlagResult<()> {
        change.validate()?;
        let mut state = self.state.write().await;
        let flag = state
            .flags
            .entry(name.to_owned())
            .or_insert_with(|| FlagConfig::new(name));
        change.apply(flag);
        Ok(())
    }

    async fn evaluation(
        &self,
        name: &str,
        scope: FlagScope<'_>,
    ) -> FeatureFlagResult<(Option<Value>, Option<FlagConfig>)> {
        let state = self.state.read().await;
        let value = memory_override(&state, name, scope);
        let config = if value.is_none() {
            state.flags.get(name).cloned()
        } else {
            None
        };
        Ok((value, config))
    }

    async fn set_value(
        &self,
        name: &str,
        scope: FlagScope<'_>,
        value: Value,
    ) -> FeatureFlagResult<()> {
        let (kind, key) = scope.parts();
        self.state
            .write()
            .await
            .values
            .entry(name.to_owned())
            .or_default()
            .insert((kind, key.to_owned()), value);
        Ok(())
    }

    async fn resolve_value(
        &self,
        name: &str,
        scope: FlagScope<'_>,
        initial: Value,
    ) -> FeatureFlagResult<Value> {
        let (kind, key) = scope.parts();
        let mut state = self.state.write().await;
        let value = state
            .values
            .entry(name.to_owned())
            .or_default()
            .entry((kind, key.to_owned()))
            .or_insert(initial);
        Ok(value.clone())
    }

    async fn forget_value(&self, name: &str, scope: FlagScope<'_>) -> FeatureFlagResult<()> {
        let (kind, key) = scope.parts();
        let mut state = self.state.write().await;
        if let Some(values) = state.values.get_mut(name) {
            values.remove(&(kind, key.to_owned()));
            if values.is_empty() {
                state.values.remove(name);
            }
        }
        Ok(())
    }

    async fn set_global_switch(&self, name: &str, enabled: bool) -> FeatureFlagResult<()> {
        let mut state = self.state.write().await;
        if enabled {
            state
                .flags
                .insert(name.to_owned(), FlagConfig::new(name).enable());
        } else {
            state
                .flags
                .entry(name.to_owned())
                .or_insert_with(|| FlagConfig::new(name))
                .enabled = false;
        }
        if let Some(values) = state.values.get_mut(name) {
            values.remove(&(0, String::new()));
            if values.is_empty() {
                state.values.remove(name);
            }
        }
        Ok(())
    }

    async fn delete(&self, name: &str) -> FeatureFlagResult<()> {
        let mut state = self.state.write().await;
        state.flags.remove(name);
        state.values.remove(name);
        Ok(())
    }

    async fn list(&self) -> FeatureFlagResult<Vec<FlagConfig>> {
        Ok(self.state.read().await.flags.values().cloned().collect())
    }
}

/// Feature flags manager. Clones share the underlying store.
#[derive(Clone)]
pub struct FeatureFlags {
    storage: Arc<dyn FlagStorage>,
    resolvers: Arc<std::collections::BTreeMap<String, Arc<dyn FeatureResolver>>>,
}

impl FeatureFlags {
    /// Create a new feature flags manager with memory storage
    pub fn new() -> Self {
        Self::with_storage(Arc::new(MemoryStorage::new()))
    }

    /// Create a feature flags manager with custom storage
    pub fn with_storage(storage: Arc<dyn FlagStorage>) -> Self {
        Self {
            storage,
            resolvers: Arc::default(),
        }
    }

    /// Resolve an exact value, a global value, or the existing boolean rules.
    /// Missing flags return `None`; explicit JSON null returns `Some(Value::Null)`.
    pub async fn value(
        &self,
        flag: &str,
        scope: FlagScope<'_>,
    ) -> FeatureFlagResult<Option<Value>> {
        self.value_with_targeting(flag, scope, Targeting::Scope)
            .await
    }

    async fn value_with_targeting(
        &self,
        flag: &str,
        scope: FlagScope<'_>,
        targeting: Targeting,
    ) -> FeatureFlagResult<Option<Value>> {
        if let Some(resolver) = self.resolvers.get(flag) {
            if let Some(value) = resolver.before(scope).await? {
                return Ok(Some(value));
            }
            if let Some(value) = self.storage.assignment(flag, scope).await? {
                return Ok(Some(value));
            }
            if let Some(config) = self.get_config(flag).await? {
                return Ok(Some(Value::Bool(evaluate(&config, flag, scope, targeting))));
            }
            let initial = resolver.resolve(scope).await?;
            return self
                .storage
                .resolve_value(flag, scope, initial)
                .await
                .map(Some);
        }
        let (value, config) = self.storage.evaluation(flag, scope).await?;
        if value.is_some() {
            return Ok(value);
        }
        config
            .map(|config| {
                config.validate()?;
                Ok(Value::Bool(evaluate(&config, flag, scope, targeting)))
            })
            .transpose()
    }

    /// Set or replace the value for exactly this scope.
    pub async fn set_value(
        &self,
        flag: &str,
        scope: FlagScope<'_>,
        value: Value,
    ) -> FeatureFlagResult<()> {
        self.storage.set_value(flag, scope, value).await
    }

    /// Persist the first value established for this exact scope.
    ///
    /// All concurrent callers receive the chosen value. A global fallback
    /// does not prevent an explicit scoped value from being established.
    pub async fn resolve_value(
        &self,
        flag: &str,
        scope: FlagScope<'_>,
        initial: Value,
    ) -> FeatureFlagResult<Value> {
        self.storage.resolve_value(flag, scope, initial).await
    }

    /// Forget only this scope's override so the normal fallback applies.
    pub async fn forget_value(&self, flag: &str, scope: FlagScope<'_>) -> FeatureFlagResult<()> {
        self.storage.forget_value(flag, scope).await
    }

    /// Check the global value or global boolean switch.
    pub async fn is_enabled(&self, flag: &str) -> FeatureFlagResult<bool> {
        Ok(is_active(
            self.value(flag, FlagScope::Global).await?.as_ref(),
        ))
    }

    /// Check the user's explicit value, global value or stable rollout.
    /// An explicit boolean-rule user list does not affect this check.
    pub async fn is_enabled_for_percentage(
        &self,
        flag: &str,
        user_id: &str,
    ) -> FeatureFlagResult<bool> {
        Ok(is_active(
            self.value_with_targeting(flag, FlagScope::User(user_id), Targeting::Percentage)
                .await?
                .as_ref(),
        ))
    }

    /// Check the user's value, global value or boolean targeting rules.
    pub async fn is_enabled_for_user(&self, flag: &str, user_id: &str) -> FeatureFlagResult<bool> {
        Ok(is_active(
            self.value(flag, FlagScope::User(user_id)).await?.as_ref(),
        ))
    }

    /// Check the group's value, global value or boolean targeting rules.
    pub async fn is_enabled_for_group(&self, flag: &str, group: &str) -> FeatureFlagResult<bool> {
        Ok(is_active(
            self.value(flag, FlagScope::Group(group)).await?.as_ref(),
        ))
    }

    /// Replace the rule with an enabled, untargeted rule and clear the global value.
    pub async fn enable(&self, flag: &str) -> FeatureFlagResult<()> {
        self.storage.set_global_switch(flag, true).await
    }

    /// Disable the global rule and clear its value. Keep scoped values and targeting.
    pub async fn disable(&self, flag: &str) -> FeatureFlagResult<()> {
        self.storage.set_global_switch(flag, false).await
    }

    /// Set percentage rollout, preserving other targeting rules.
    pub async fn set_percentage(&self, flag: &str, percentage: f64) -> FeatureFlagResult<()> {
        validate_percentage(percentage)?;
        self.storage
            .update(flag, FlagUpdate::SetPercentage(percentage))
            .await
    }

    /// Replace the explicit user list, preserving other targeting rules.
    pub async fn enable_for_users(
        &self,
        flag: &str,
        user_ids: Vec<String>,
    ) -> FeatureFlagResult<()> {
        self.storage
            .update(flag, FlagUpdate::ReplaceUsers(user_ids))
            .await
    }

    /// Replace the explicit group list, preserving other targeting rules.
    pub async fn enable_for_groups(
        &self,
        flag: &str,
        groups: Vec<String>,
    ) -> FeatureFlagResult<()> {
        self.storage
            .update(flag, FlagUpdate::ReplaceGroups(groups))
            .await
    }

    /// Get a flag configuration.
    pub async fn get_config(&self, flag: &str) -> FeatureFlagResult<Option<FlagConfig>> {
        let flag = self.storage.get(flag).await?;
        if let Some(flag) = &flag {
            flag.validate()?;
        }
        Ok(flag)
    }

    /// Replace the entire flag configuration.
    pub async fn set_config(&self, config: FlagConfig) -> FeatureFlagResult<()> {
        config.validate()?;
        self.storage.set(config).await
    }

    /// Delete the rule and all its scoped values.
    pub async fn delete(&self, flag: &str) -> FeatureFlagResult<()> {
        self.storage.delete(flag).await
    }

    /// List all flags
    pub async fn list(&self) -> FeatureFlagResult<Vec<FlagConfig>> {
        self.storage.list().await
    }
}

impl Default for FeatureFlags {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_flag_enable_disable() {
        let flags = FeatureFlags::new();

        assert!(!flags.is_enabled("new_feature").await.unwrap());

        flags.enable("new_feature").await.unwrap();
        assert!(flags.is_enabled("new_feature").await.unwrap());

        flags.disable("new_feature").await.unwrap();
        assert!(!flags.is_enabled("new_feature").await.unwrap());
    }

    #[tokio::test]
    async fn test_percentage_rollout() {
        let flags = FeatureFlags::new();
        flags.set_percentage("beta_feature", 50.0).await.unwrap();

        // This fixed cohort locks the versioned rollout assignment.
        let mut enabled_count = 0;
        for i in 0..100 {
            let user_id = format!("user_{}", i);
            if flags
                .is_enabled_for_percentage("beta_feature", &user_id)
                .await
                .unwrap()
            {
                enabled_count += 1;
            }
        }

        assert_eq!(enabled_count, 51);
    }

    #[tokio::test]
    async fn test_user_targeting() {
        let flags = FeatureFlags::new();
        flags
            .enable_for_users(
                "premium_feature",
                vec!["user_1".to_string(), "user_2".to_string()],
            )
            .await
            .unwrap();

        assert!(flags
            .is_enabled_for_user("premium_feature", "user_1")
            .await
            .unwrap());
        assert!(flags
            .is_enabled_for_user("premium_feature", "user_2")
            .await
            .unwrap());
        assert!(!flags
            .is_enabled_for_user("premium_feature", "user_3")
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn test_group_targeting() {
        let flags = FeatureFlags::new();
        flags
            .enable_for_groups("beta_feature", vec!["beta_testers".to_string()])
            .await
            .unwrap();

        assert!(flags
            .is_enabled_for_group("beta_feature", "beta_testers")
            .await
            .unwrap());
        assert!(!flags
            .is_enabled_for_group("beta_feature", "regular_users")
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn test_flag_config() {
        let flags = FeatureFlags::new();
        let config = FlagConfig::new("test_flag")
            .enable()
            .percentage(25.0)
            .for_users(vec!["user_1".to_string()]);

        flags.set_config(config.clone()).await.unwrap();

        let retrieved = flags.get_config("test_flag").await.unwrap();
        assert!(retrieved.is_some());

        let retrieved = retrieved.unwrap();
        assert_eq!(retrieved.name, "test_flag");
        assert!(retrieved.enabled);
        assert_eq!(retrieved.percentage, Some(25.0));
        assert_eq!(retrieved.user_ids, vec!["user_1"]);
    }

    #[tokio::test]
    async fn test_list_flags() {
        let flags = FeatureFlags::new();

        flags.enable("flag_1").await.unwrap();
        flags.enable("flag_2").await.unwrap();
        flags.enable("flag_3").await.unwrap();

        let list = flags.list().await.unwrap();
        assert_eq!(list.len(), 3);
    }

    #[tokio::test]
    async fn test_delete_flag() {
        let flags = FeatureFlags::new();
        flags.enable("test_flag").await.unwrap();

        assert!(flags.is_enabled("test_flag").await.unwrap());

        flags.delete("test_flag").await.unwrap();
        assert!(!flags.is_enabled("test_flag").await.unwrap());
    }

    #[tokio::test]
    async fn test_invalid_percentage() {
        let flags = FeatureFlags::new();
        let result = flags.set_percentage("test", 150.0).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_enabled_overrides_all() {
        let flags = FeatureFlags::new();

        // Set up a complex config
        let config = FlagConfig::new("complex_flag")
            .enable()
            .percentage(10.0)
            .for_users(vec!["user_1".to_string()]);

        flags.set_config(config).await.unwrap();

        // Even if user is not in the 10% or user_ids, enabled=true should make it available
        assert!(flags
            .is_enabled_for_user("complex_flag", "any_user")
            .await
            .unwrap());
    }

    #[test]
    fn rollout_bucket_is_stable_and_uses_fractional_percentages() {
        for (flag, identity, lower, upper) in [
            ("onboarding", "alice", 39.54, 39.55),
            ("onboarding", "bob", 70.65, 70.66),
            ("onboarding", "🔧", 80.48, 80.49),
            ("a:b", "c", 31.25, 31.26),
            ("a", "b:c", 82.74, 82.75),
        ] {
            assert!(!in_rollout(flag, identity, 0.0));
            assert!(!in_rollout(flag, identity, lower));
            assert!(in_rollout(flag, identity, upper));
            assert!(in_rollout(flag, identity, 100.0));
        }
    }

    #[tokio::test]
    async fn invalid_percentages_leave_existing_flags_unchanged() {
        let flags = FeatureFlags::new();
        let store = MemoryStorage::new();
        for value in [-0.001, 100.001, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(matches!(
                store
                    .set(FlagConfig::new("release").percentage(value))
                    .await,
                Err(FeatureFlagError::InvalidPercentage(_))
            ));
        }
        assert!(store.get("release").await.unwrap().is_none());

        flags.set_percentage("release", 25.125).await.unwrap();
        for value in [-0.001, 100.001, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(matches!(
                flags
                    .set_config(FlagConfig::new("release").enable().percentage(value))
                    .await,
                Err(FeatureFlagError::InvalidPercentage(_))
            ));
            assert!(matches!(
                flags.set_percentage("release", value).await,
                Err(FeatureFlagError::InvalidPercentage(_))
            ));
        }
        let config = flags.get_config("release").await.unwrap().unwrap();
        assert_eq!(config.percentage, Some(25.125));
        assert!(!config.enabled);
    }
}
