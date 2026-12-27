use crate::{is_active, FeatureFlagError, FeatureFlagResult, FeatureFlags, FlagScope};
use serde_json::Value;
use std::future::Future;

tokio::task_local! {
    static CURRENT: FeatureFlags;
}

/// Task-local feature facade. An HTTP application supplies its own store.
/// A new Tokio task must select its store explicitly. A missing store is an
/// error so a worker cannot silently fall back to process-local flags.
///
/// ```
/// use rf_feature_flags::{Feature, FeatureFlagResult, FeatureFlags};
/// use serde_json::json;
///
/// # #[tokio::main]
/// # async fn main() -> FeatureFlagResult<()> {
/// let store = FeatureFlags::new();
/// Feature::with_store(store, async {
///     let viewer = Feature::for_user("42");
///     viewer.set("dashboard", json!({"layout": "compact"})).await?;
///     assert!(viewer.active("dashboard").await?);
///     assert!(!Feature::active("dashboard").await?);
///     Ok(())
/// }).await
/// # }
/// ```
pub struct Feature;

impl Feature {
    /// Select a store for one future. Nested scopes restore their caller's
    /// selection when the future returns, unwinds or is dropped.
    pub async fn with_store<F: Future>(store: FeatureFlags, future: F) -> F::Output {
        CURRENT.scope(store, future).await
    }

    /// Get a shared handle for custom operations or explicit worker startup.
    pub fn store() -> FeatureFlagResult<FeatureFlags> {
        CURRENT.try_with(Clone::clone).map_err(|_| {
            FeatureFlagError::StorageError(
                "No feature store in this task. Use Feature::with_store or Application::with_feature_flags.".into(),
            )
        })
    }

    /// Use a verified user identifier. Groups with the same ID are distinct.
    pub fn for_user(id: &str) -> FlagScope<'_> {
        FlagScope::User(id)
    }

    pub fn for_group(id: &str) -> FlagScope<'_> {
        FlagScope::Group(id)
    }

    /// Check the global switch. An absent flag is inactive.
    pub async fn active(name: &str) -> FeatureFlagResult<bool> {
        FlagScope::Global.active(name).await
    }

    pub async fn value(name: &str) -> FeatureFlagResult<Option<Value>> {
        FlagScope::Global.value(name).await
    }

    pub async fn set(name: &str, value: Value) -> FeatureFlagResult<()> {
        FlagScope::Global.set(name, value).await
    }

    /// Enable the global rule. Explicit user and group values take precedence.
    pub async fn activate(name: &str) -> FeatureFlagResult<()> {
        Self::store()?.enable(name).await
    }

    /// Turn off the global rule. Targeting and scoped values are retained.
    pub async fn deactivate(name: &str) -> FeatureFlagResult<()> {
        Self::store()?.disable(name).await
    }

    /// Delete the rule and all stored variants in this store's namespace.
    pub async fn purge(name: &str) -> FeatureFlagResult<()> {
        Self::store()?.delete(name).await
    }
}

/// Operations on an identity use the store selected when they are awaited.
impl FlagScope<'_> {
    pub async fn active(self, name: &str) -> FeatureFlagResult<bool> {
        Ok(is_active(self.value(name).await?.as_ref()))
    }

    pub async fn value(self, name: &str) -> FeatureFlagResult<Option<Value>> {
        Feature::store()?.value(name, self).await
    }

    pub async fn set(self, name: &str, value: Value) -> FeatureFlagResult<()> {
        Feature::store()?.set_value(name, self, value).await
    }

    /// Keep the first explicit value established for this scope.
    pub async fn resolve(self, name: &str, initial: Value) -> FeatureFlagResult<Value> {
        Feature::store()?.resolve_value(name, self, initial).await
    }

    pub async fn activate(self, name: &str) -> FeatureFlagResult<()> {
        match self {
            Self::Global => Feature::activate(name).await,
            _ => self.set(name, Value::Bool(true)).await,
        }
    }

    pub async fn deactivate(self, name: &str) -> FeatureFlagResult<()> {
        match self {
            Self::Global => Feature::deactivate(name).await,
            _ => self.set(name, Value::Bool(false)).await,
        }
    }

    /// Remove only this override and resume normal fallback.
    pub async fn forget(self, name: &str) -> FeatureFlagResult<()> {
        Feature::store()?.forget_value(name, self).await
    }
}
