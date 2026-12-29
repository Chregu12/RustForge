//! Model identity operations on RustForge collections.

use rf_orm::Collection;
use sea_orm::{
    sea_query::{IntoValueTuple, ValueTuple},
    ModelTrait,
};
use std::collections::{HashMap, HashSet};

/// Collection operations that use the full SeaORM primary key rather than
/// comparing every model attribute.
pub trait ModelCollection<M>: Sized {
    fn model_keys(&self) -> Vec<ValueTuple>;
    fn find_model(&self, key: impl IntoValueTuple) -> Option<&M>;
    fn only_models(self, keys: impl IntoIterator<Item = impl IntoValueTuple>) -> Self;
    fn except_models(self, keys: impl IntoIterator<Item = impl IntoValueTuple>) -> Self;
    fn unique_models(self) -> Self;
    fn merge_models(self, other: Self) -> Self;
    fn intersect_models(self, other: &Self) -> Self;
    fn diff_models(self, other: &Self) -> Self;
}

impl<M: ModelTrait> ModelCollection<M> for Collection<M> {
    fn model_keys(&self) -> Vec<ValueTuple> {
        self.iter().map(ModelTrait::get_primary_key_value).collect()
    }

    fn find_model(&self, key: impl IntoValueTuple) -> Option<&M> {
        let key = key.into_value_tuple();
        self.iter()
            .find(|model| model.get_primary_key_value() == key)
    }

    fn only_models(self, keys: impl IntoIterator<Item = impl IntoValueTuple>) -> Self {
        let keys: HashSet<_> = keys
            .into_iter()
            .map(IntoValueTuple::into_value_tuple)
            .collect();
        self.filter(|model| keys.contains(&model.get_primary_key_value()))
    }

    fn except_models(self, keys: impl IntoIterator<Item = impl IntoValueTuple>) -> Self {
        let keys: HashSet<_> = keys
            .into_iter()
            .map(IntoValueTuple::into_value_tuple)
            .collect();
        self.reject(|model| keys.contains(&model.get_primary_key_value()))
    }

    fn unique_models(self) -> Self {
        self.merge_models(Collection::empty())
    }

    fn merge_models(self, other: Self) -> Self {
        let mut merged = Vec::with_capacity(self.count().saturating_add(other.count()));
        let mut positions = HashMap::new();
        for model in self.into_iter().chain(other) {
            let key = model.get_primary_key_value();
            if let Some(position) = positions.get(&key).copied() {
                merged[position] = model;
            } else {
                positions.insert(key, merged.len());
                merged.push(model);
            }
        }
        Collection::new(merged)
    }

    fn intersect_models(self, other: &Self) -> Self {
        self.only_models(other.model_keys())
    }

    fn diff_models(self, other: &Self) -> Self {
        self.except_models(other.model_keys())
    }
}
