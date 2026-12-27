use crate::{is_active, Feature, FeatureFlagResult, FeatureFlags, FlagScope};
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;

/// The resolved state of one explicitly requested flag in a view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FeatureViewEntry {
    pub active: bool,
    /// Whether a scoped/global value or a boolean rule existed.
    pub present: bool,
    /// JSON null can be either an explicit value or a missing flag. Check `present`.
    pub value: Option<Value>,
}

/// Owned feature values that can be passed to a Tera template under a named key.
///
/// Contains only explicitly requested flags. It has no store or identity and
/// rendering cannot perform lookups. Create a fresh snapshot for each request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct FeatureViewSnapshot(BTreeMap<String, FeatureViewEntry>);

impl FeatureViewSnapshot {
    /// Look up a flag included when the snapshot was created.
    pub fn get(&self, name: &str) -> Option<&FeatureViewEntry> {
        self.0.get(name)
    }
}

impl FeatureFlags {
    /// Resolve the flag names the application chose to expose to a view.
    ///
    /// Missing flags produce inactive entries. Any storage error fails the whole
    /// snapshot. Use a fixed allowlist and treat rich values as renderable data.
    pub async fn view_snapshot(
        &self,
        scope: FlagScope<'_>,
        names: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> FeatureFlagResult<FeatureViewSnapshot> {
        let mut entries = BTreeMap::new();
        for name in names {
            let name = name.as_ref();
            if entries.contains_key(name) {
                continue;
            }
            let value = self.value(name, scope).await?;
            entries.insert(
                name.to_owned(),
                FeatureViewEntry {
                    active: is_active(value.as_ref()),
                    present: value.is_some(),
                    value,
                },
            );
        }
        Ok(FeatureViewSnapshot(entries))
    }
}

impl FlagScope<'_> {
    /// Resolve explicitly named flags for this identity using the current store.
    pub async fn view_snapshot(
        self,
        names: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> FeatureFlagResult<FeatureViewSnapshot> {
        Feature::store()?.view_snapshot(self, names).await
    }
}
