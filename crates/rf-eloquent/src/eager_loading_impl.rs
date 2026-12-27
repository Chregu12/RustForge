//! # Concrete Eager Loading Implementation
//!
//! Batch relationship queries with typed SeaORM projections.

use sea_orm::{
    ColumnTrait, DatabaseConnection, DbErr, EntityTrait, ExprTrait, JoinType, ModelTrait,
    QueryFilter, QueryOrder, QueryTrait, Value,
};
use std::collections::HashMap;
use std::fmt::Debug;

use crate::eager_loading::{EagerLoadError, EagerLoadResult};

/// A concrete eager loader that works with serializable models
pub struct ConcreteEagerLoader<'a> {
    db: &'a DatabaseConnection,
}

impl<'a> ConcreteEagerLoader<'a> {
    /// Create a new concrete eager loader
    pub fn new(db: &'a DatabaseConnection) -> Self {
        Self { db }
    }

    /// Load a has-many relationship using IN clause
    ///
    /// This prevents N+1 queries by:
    /// 1. Extracting all parent IDs
    /// 2. Loading ALL related records in ONE query: WHERE foreign_key IN (ids...)
    /// 3. Grouping related records by foreign key
    /// 4. Distributing them back to parent models
    ///
    /// # Example
    /// ```ignore
    /// // Instead of 101 queries (1 + 100):
    /// for user in users {
    ///     let posts = Post::find().filter(post::Column::UserId.eq(user.id)).all(db).await?; // N queries!
    /// }
    ///
    /// // We do 2 queries total:
    /// let user_ids: Vec<i64> = users.iter().map(|u| u.id).collect();
    /// let all_posts = Post::find()
    ///     .filter(post::Column::UserId.is_in(user_ids)) // 1 query for ALL posts!
    ///     .all(db)
    ///     .await?;
    /// ```
    pub async fn load_has_many<E, M, K>(
        &self,
        parent_ids: &[K],
        foreign_key_column: E::Column,
    ) -> EagerLoadResult<Vec<M>>
    where
        E: EntityTrait<Model = M>,
        M: Send + Sync,
        K: Into<sea_orm::Value> + Clone + Debug,
        E::Column: ColumnTrait,
    {
        if parent_ids.is_empty() {
            return Ok(Vec::new());
        }

        tracing::debug!(
            "Loading has-many relationship for {} parent IDs using column {:?}",
            parent_ids.len(),
            foreign_key_column
        );

        let values = crate::keys::bindings(foreign_key_column, parent_ids)?;
        let related_models = crate::scopes::scoped_select::<E>()
            .filter(foreign_key_column.is_in(values))
            .all(self.db)
            .await
            .map_err(EagerLoadError::DatabaseError)?;

        tracing::debug!(
            "Loaded {} related models in single query (prevented {} additional queries)",
            related_models.len(),
            parent_ids.len() - 1
        );

        Ok(related_models)
    }

    /// Load a belongs-to relationship for multiple parents
    ///
    /// Similar to has-many, but loads parent records for multiple children.
    pub async fn load_belongs_to<E, M, K>(
        &self,
        foreign_key_values: &[K],
        primary_key_column: E::Column,
    ) -> EagerLoadResult<Vec<M>>
    where
        E: EntityTrait<Model = M>,
        M: Send + Sync,
        K: Into<sea_orm::Value> + Clone + Debug,
        E::Column: ColumnTrait,
    {
        if foreign_key_values.is_empty() {
            return Ok(Vec::new());
        }

        tracing::debug!(
            "Loading belongs-to relationship for {} foreign keys",
            foreign_key_values.len()
        );

        let values = crate::keys::bindings(primary_key_column, foreign_key_values)?;

        let related_models = crate::scopes::scoped_select::<E>()
            .filter(primary_key_column.is_in(values))
            .all(self.db)
            .await
            .map_err(EagerLoadError::DatabaseError)?;

        tracing::debug!(
            "Loaded {} related models in single query",
            related_models.len()
        );

        Ok(related_models)
    }

    /// Join a pivot table once and group related models by the requested parent key.
    ///
    /// Repeated parent IDs share one group. Parents with no matching rows have
    /// an empty vector. Each pivot row contributes its own related projection,
    /// ordered by the related key. The two pivot columns reference the parent
    /// and related entities respectively. The pivot model must describe the
    /// columns stored by that table.
    pub async fn load_belongs_to_many<RE, PE, M, K>(
        &self,
        parent_ids: &[K],
        foreign_pivot_key: PE::Column,
        related_pivot_key: PE::Column,
        related_primary_key: RE::Column,
    ) -> EagerLoadResult<HashMap<K, Vec<M>>>
    where
        RE: EntityTrait,
        PE: EntityTrait,
        M: sea_orm::FromQueryResult + Send + Sync,
        K: Into<sea_orm::Value> + Clone + Debug + std::hash::Hash + Eq + std::fmt::Display,
        <RE as EntityTrait>::Column: ColumnTrait,
        <PE as EntityTrait>::Column: ColumnTrait,
        PE::Model: sea_orm::ModelTrait,
    {
        if parent_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut parents = HashMap::with_capacity(parent_ids.len());
        let mut groups = HashMap::with_capacity(parent_ids.len());
        let mut values = Vec::with_capacity(parent_ids.len());
        for id in parent_ids {
            if groups.contains_key(id) {
                continue;
            }
            let value = crate::keys::binding(foreign_pivot_key, id.clone().into())?;
            if parents.insert(parent_key(&value), id).is_some() {
                return Err(EagerLoadError::InvalidPath(
                    "distinct parent keys have the same database representation".into(),
                ));
            }
            values.push(value);
            groups.insert(id.clone(), Vec::new());
        }

        // SelectTwoRequired prefixes both sets of columns. A related table
        // and its pivot may each contain an id or a column with the same name.
        let pivot = crate::scopes::scoped_select::<PE>()
            .filter(foreign_pivot_key.is_in(values))
            .into_query();
        let mut related = crate::scopes::scoped_select::<RE>();
        QueryTrait::query(&mut related).join_subquery(
            JoinType::InnerJoin,
            pivot,
            PE::default(),
            sea_orm::sea_query::Expr::col((RE::default(), related_primary_key))
                .equals((PE::default(), related_pivot_key)),
        );
        let rows = related
            .order_by_asc(related_primary_key)
            .select_two_required(PE::default())
            .into_model::<M, PE::Model>()
            .all(self.db)
            .await?;

        for (model, pivot) in rows {
            let key = parent_key(&pivot.get(foreign_pivot_key));
            let group = parents
                .get(&key)
                .and_then(|id| groups.get_mut(*id))
                .ok_or_else(|| {
                    DbErr::Custom("pivot key does not match a requested parent".into())
                })?;
            group.push(model);
        }
        Ok(groups)
    }
}

// Callers can bind a wider integer than the pivot model (e.g. i64 and i32).
// Preserve the original SQL binding type and normalize only for grouping.
pub(crate) fn parent_key(value: &Value) -> Value {
    match value {
        Value::TinyInt(Some(n)) => Value::from(i64::from(*n)),
        Value::SmallInt(Some(n)) => Value::from(i64::from(*n)),
        Value::Int(Some(n)) => Value::from(i64::from(*n)),
        Value::TinyUnsigned(Some(n)) => Value::from(i64::from(*n)),
        Value::SmallUnsigned(Some(n)) => Value::from(i64::from(*n)),
        Value::Unsigned(Some(n)) => Value::from(i64::from(*n)),
        Value::BigUnsigned(Some(n)) => i64::try_from(*n)
            .map(Value::from)
            .unwrap_or_else(|_| value.clone()),
        other => other.clone(),
    }
}

/// Helper struct for grouping loaded models by foreign key
#[derive(Debug)]
pub struct GroupedModels<K, M> {
    groups: HashMap<K, Vec<M>>,
}

impl<K, M> GroupedModels<K, M>
where
    K: std::hash::Hash + Eq,
{
    /// Create a new grouped models collection
    pub fn new() -> Self {
        Self {
            groups: HashMap::new(),
        }
    }

    /// Add a model to a group
    pub fn add(&mut self, key: K, model: M) {
        self.groups.entry(key).or_default().push(model);
    }

    /// Get all models for a key
    pub fn get(&self, key: &K) -> Option<&Vec<M>> {
        self.groups.get(key)
    }

    /// Take all models for a key (consuming them)
    pub fn take(&mut self, key: &K) -> Vec<M>
    where
        K: Clone,
    {
        self.groups.remove(key).unwrap_or_default()
    }

    /// Get the number of groups
    pub fn len(&self) -> usize {
        self.groups.len()
    }

    /// Check if empty
    pub fn is_empty(&self) -> bool {
        self.groups.is_empty()
    }
}

impl<K, M> Default for GroupedModels<K, M>
where
    K: std::hash::Hash + Eq,
{
    fn default() -> Self {
        Self::new()
    }
}

/// Extension trait to add grouping capability to any iterator of models
pub trait GroupBy<K, M>: Iterator<Item = (K, M)>
where
    K: std::hash::Hash + Eq,
{
    /// Group models by the key
    fn group_by_key(self) -> GroupedModels<K, M>
    where
        Self: Sized,
    {
        let mut grouped = GroupedModels::new();
        for (key, model) in self {
            grouped.add(key, model);
        }
        grouped
    }
}

impl<K, M, I> GroupBy<K, M> for I
where
    I: Iterator<Item = (K, M)>,
    K: std::hash::Hash + Eq,
{
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_grouped_models() {
        let mut grouped = GroupedModels::new();

        grouped.add(1, "post1");
        grouped.add(1, "post2");
        grouped.add(2, "post3");

        assert_eq!(grouped.len(), 2);
        assert_eq!(grouped.get(&1).unwrap().len(), 2);
        assert_eq!(grouped.get(&2).unwrap().len(), 1);
        assert_eq!(grouped.get(&3), None);
    }

    #[test]
    fn test_grouped_models_take() {
        let mut grouped = GroupedModels::new();

        grouped.add(1, "post1");
        grouped.add(1, "post2");

        let posts = grouped.take(&1);
        assert_eq!(posts.len(), 2);
        assert_eq!(grouped.get(&1), None); // Should be removed after take
    }

    #[test]
    fn test_group_by_trait() {
        let items = vec![(1, "a"), (1, "b"), (2, "c")];

        let grouped = items.into_iter().group_by_key();
        assert_eq!(grouped.len(), 2);
        assert_eq!(grouped.get(&1).unwrap().len(), 2);
    }
}
