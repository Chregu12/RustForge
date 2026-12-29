//! Durable model identifiers for restoring collections inside workers.

use crate::{apply_global_scopes, EagerLoadError, EagerLoadRelation, EagerLoadable, EagerLoader};
use sea_orm::{
    sea_query::{IntoValueTuple, ValueTuple},
    ColumnTrait, Condition, DbErr, EntityTrait, Iterable, ModelTrait, PrimaryKeyToColumn,
    PrimaryKeyTrait, QueryFilter, Select,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use thiserror::Error;

/// A serializable collection of model identifiers and per-model eager paths.
/// Choose its primary-key type in the application's job payload.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelReferences<K> {
    #[serde(default = "wire_version")]
    version: u8,
    models: Vec<ModelReference<K>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ModelReference<K> {
    id: K,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    relations: Vec<String>,
}

fn wire_version() -> u8 {
    1
}

#[derive(Debug, Error)]
pub enum RestoreModelsError {
    #[error("Unsupported model references version {0}")]
    UnsupportedVersion(u8),
    #[error("Eager relationship '{0}' is outside the restoration policy")]
    UnapprovedRelation(String),
    #[error("A referenced model at index {0} is missing or inaccessible")]
    MissingModel(usize),
    #[error("The referenced model at index {0} has an invalid primary key")]
    InvalidKey(usize),
    #[error(transparent)]
    Database(#[from] DbErr),
    #[error(transparent)]
    Relationship(#[from] EagerLoadError),
}

impl<K> ModelReferences<K> {
    /// Capture keys and the loaded paths reported by the caller. A candidate
    /// path is retained only if its root is present in the eager cache.
    pub fn capture<M: EagerLoadable>(
        models: &[M],
        identify: impl Fn(&M) -> K,
        loaded_paths: impl Fn(&M) -> Vec<String>,
    ) -> Self {
        let models = models
            .iter()
            .map(|model| {
                let mut relations = loaded_paths(model);
                relations.retain(|path| {
                    path.split('.')
                        .next()
                        .is_some_and(|root| model.get_loaded_relation(root).is_some())
                });
                relations.sort_unstable();
                relations.dedup();
                ModelReference {
                    id: identify(model),
                    relations,
                }
            })
            .collect();
        Self {
            version: wire_version(),
            models,
        }
    }

    /// Discard eager paths before serializing while preserving identities.
    pub fn without_relations(mut self) -> Self {
        for model in &mut self.models {
            model.relations.clear();
        }
        self
    }

    /// Restore records and declared relations from the worker's connection.
    /// Supply an authorized base query, an allowlist of eager paths, and any
    /// tenant constraints when constructing the worker's eager loader.
    /// Missing or inaccessible records abort restoration.
    pub async fn restore<E, M>(
        self,
        scope: Select<E>,
        loader: &EagerLoader,
        allowed_paths: &[&str],
        hydrate: impl Fn(E::Model) -> M,
    ) -> Result<Vec<M>, RestoreModelsError>
    where
        E: EntityTrait,
        E::PrimaryKey: PrimaryKeyTrait<ValueType = K>,
        K: IntoValueTuple,
        M: EagerLoadable + 'static,
    {
        if self.version != wire_version() {
            return Err(RestoreModelsError::UnsupportedVersion(self.version));
        }

        let count = self.models.len();
        let primary_columns = E::PrimaryKey::iter().count();
        let mut groups: BTreeMap<Vec<String>, Vec<(usize, ValueTuple)>> = BTreeMap::new();
        for (index, model) in self.models.into_iter().enumerate() {
            let mut paths = model.relations;
            for path in &paths {
                if !allowed_paths.contains(&path.as_str()) {
                    return Err(RestoreModelsError::UnapprovedRelation(path.clone()));
                }
            }
            paths.sort_unstable();
            paths.dedup();
            let key = model.id.into_value_tuple();
            if key.arity() != primary_columns || key.iter().any(|value| !value.is_some()) {
                return Err(RestoreModelsError::InvalidKey(index));
            }
            groups.entry(paths).or_default().push((index, key));
        }
        let mut plans = Vec::with_capacity(groups.len());
        for (paths, identities) in groups {
            let relations: Vec<_> = paths
                .iter()
                .map(|path| EagerLoadRelation::from_path(path))
                .collect();
            loader.load::<M>(&mut [], &relations).await?;
            plans.push((relations, identities));
        }

        let scope = apply_global_scopes(scope);
        let mut restored = Vec::with_capacity(count);
        for (relations, identities) in plans {
            let mut rows = HashMap::new();
            // Bound parameters and predicate depth across supported SQL backends.
            let batch_size = (900 / primary_columns.max(1)).clamp(1, 100);
            for chunk in identities.chunks(batch_size) {
                let mut where_keys = Condition::any();
                for (_, key) in chunk {
                    let mut exact = Condition::all();
                    for (column, part) in E::PrimaryKey::iter().zip(key.iter()) {
                        exact = exact.add(column.into_column().eq(part.clone()));
                    }
                    where_keys = where_keys.add(exact);
                }
                let models = scope
                    .clone()
                    .filter(where_keys)
                    .all(loader.connection())
                    .await?;
                rows.extend(
                    models
                        .into_iter()
                        .map(|model| (model.get_primary_key_value(), model)),
                );
            }

            let mut models = Vec::with_capacity(identities.len());
            let mut positions = Vec::with_capacity(identities.len());
            for (index, key) in identities {
                let row = rows
                    .get(&key)
                    .ok_or(RestoreModelsError::MissingModel(index))?;
                positions.push(index);
                models.push(hydrate(row.clone()));
            }
            loader.load(&mut models, &relations).await?;
            restored.extend(positions.into_iter().zip(models));
        }
        restored.sort_unstable_by_key(|(position, _)| *position);
        Ok(restored.into_iter().map(|(_, model)| model).collect())
    }
}
