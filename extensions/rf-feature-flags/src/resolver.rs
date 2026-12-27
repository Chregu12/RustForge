use crate::{Feature, FeatureFlagError, FeatureFlagResult, FeatureFlags, FlagScope};
use async_trait::async_trait;
use serde_json::Value;
use std::{collections::BTreeMap, sync::Arc};

/// Application code that selects the initial value for a viewer.
/// The store commits the winning value atomically. A concurrent first read on
/// different workers can call `resolve` more than once, so avoid side effects.
#[async_trait]
pub trait FeatureResolver: Send + Sync + 'static {
    /// Set a stable name when persisted values must survive renaming a Rust type.
    fn name(&self) -> &'static str {
        std::any::type_name::<Self>()
    }

    /// Return a temporary override before consulting storage, for example a
    /// maintenance switch. `None` continues ordinary evaluation.
    async fn before(&self, _scope: FlagScope<'_>) -> FeatureFlagResult<Option<Value>> {
        Ok(None)
    }

    /// Compute a JSON variant only when there is no stored assignment or rule.
    async fn resolve(&self, scope: FlagScope<'_>) -> FeatureFlagResult<Value>;
}

#[doc(hidden)]
pub struct Registration {
    pub make: fn() -> Arc<dyn FeatureResolver>,
}
inventory::collect!(Registration);

/// Include a `Default` resolver in discovery for linked applications. Each
/// store builds its own instances when [`FeatureFlags::discover`] is called.
///
/// ```
/// use rf_feature_flags::{register_feature, resolver_trait, FeatureFlags, FeatureResolver, FeatureFlagResult, FlagScope};
/// #[derive(Default)]
/// struct Dashboard;
///
/// #[resolver_trait]
/// impl FeatureResolver for Dashboard {
///     fn name(&self) -> &'static str { "dashboard" }
///     async fn resolve(&self, viewer: FlagScope<'_>) -> FeatureFlagResult<serde_json::Value> {
///         Ok(serde_json::json!(matches!(viewer, FlagScope::Group("preview"))))
///     }
/// }
/// register_feature!(Dashboard);
/// let flags = FeatureFlags::new().discover().unwrap();
/// assert_eq!(flags.defined(), ["dashboard"]);
/// ```
#[macro_export]
macro_rules! register_feature {
    ($resolver:ty $(,)?) => {
        $crate::inventory::submit! {
            $crate::Registration {
                make: || ::std::sync::Arc::new(<$resolver as ::std::default::Default>::default()),
            }
        }
    };
}

impl FeatureFlags {
    fn install(&mut self, resolver: Arc<dyn FeatureResolver>) -> FeatureFlagResult<()> {
        let name = resolver.name();
        if name.trim().is_empty() || name.contains('\0') || self.resolvers.contains_key(name) {
            return Err(FeatureFlagError::Definition(format!(
                "empty or duplicate name {name:?}"
            )));
        }
        Arc::make_mut(&mut self.resolvers).insert(name.to_owned(), resolver);
        Ok(())
    }

    /// Discover feature definitions contributed from any linked Rust module.
    /// Duplicate definitions fail at startup, independent of link order.
    pub fn discover(mut self) -> FeatureFlagResult<Self> {
        let mut definitions: Vec<_> = inventory::iter::<Registration>
            .into_iter()
            .map(|registration| (registration.make)())
            .collect();
        definitions.sort_by_key(|resolver| resolver.name());
        for resolver in definitions {
            self.install(resolver)?;
        }
        Ok(self)
    }

    /// Register a resolver with dependencies supplied by the application.
    pub fn define(mut self, resolver: impl FeatureResolver) -> FeatureFlagResult<Self> {
        self.install(Arc::new(resolver))?;
        Ok(self)
    }

    /// Deterministic list of registered definitions, even before their first use.
    pub fn defined(&self) -> Vec<&str> {
        self.resolvers.keys().map(String::as_str).collect()
    }

    /// Evaluate registered definitions and stored feature names for this identity.
    pub async fn all(&self, scope: FlagScope<'_>) -> FeatureFlagResult<BTreeMap<String, Value>> {
        let mut names = self.storage.names().await?;
        names.extend(self.resolvers.keys().cloned());
        names.sort();
        names.dedup();
        let mut result = BTreeMap::new();
        for name in names {
            if let Some(value) = self.value(&name, scope).await? {
                result.insert(name, value);
            }
        }
        Ok(result)
    }

    /// Update existing assignments, leaving rules for unassigned scopes intact.
    pub async fn update_assignments(&self, flag: &str, value: Value) -> FeatureFlagResult<u64> {
        self.storage.update_assignments(flag, value).await
    }
}

impl Feature {
    pub fn defined() -> FeatureFlagResult<Vec<String>> {
        Ok(Self::store()?.resolvers.keys().cloned().collect())
    }

    pub async fn all() -> FeatureFlagResult<BTreeMap<String, Value>> {
        FlagScope::Global.all().await
    }

    pub async fn activate_for_everyone(flag: &str, value: Value) -> FeatureFlagResult<u64> {
        Self::store()?.update_assignments(flag, value).await
    }

    pub async fn deactivate_for_everyone(flag: &str) -> FeatureFlagResult<u64> {
        Self::activate_for_everyone(flag, Value::Bool(false)).await
    }

    pub async fn inactive(name: &str) -> FeatureFlagResult<bool> {
        FlagScope::Global.inactive(name).await
    }
}

impl FlagScope<'_> {
    pub async fn all(self) -> FeatureFlagResult<BTreeMap<String, Value>> {
        Feature::store()?.all(self).await
    }

    pub async fn inactive(self, name: &str) -> FeatureFlagResult<bool> {
        Ok(!self.active(name).await?)
    }

    pub async fn all_active(self, names: &[&str]) -> FeatureFlagResult<bool> {
        for name in names {
            if !self.active(name).await? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub async fn some_active(self, names: &[&str]) -> FeatureFlagResult<bool> {
        for name in names {
            if self.active(name).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Evaluate one feature once. Only the selected callback runs.
    pub async fn when<T>(
        self,
        name: &str,
        active: impl FnOnce(Value) -> T,
        inactive: impl FnOnce() -> T,
    ) -> FeatureFlagResult<T> {
        Ok(match self.value(name).await? {
            Some(value) if value != Value::Bool(false) => active(value),
            _ => inactive(),
        })
    }
}
