//! Load related rows for a filtered SeaORM query or an existing slice of models.
//!
//! A request-scoped [EagerLoader] maps names to typed [RelationshipLoader]s.
//! Register relations for each parent model in the path. The loader validates
//! paths before querying and merges common prefixes. Each [EagerLoadable] model
//! receives a boxed `Vec<Related>` per requested relationship, including an
//! empty vector when nothing matched.
//!
//! `register_has_many` applies a foreign-key predicate. Choose
//! `register_has_many_where` to add a condition such as tenant membership.
//! Share loaders across requests only when their scope is also shared.
//!
//! ```rust,no_run
//! use rf_eloquent::{EagerLoadResult, EagerLoadable, EagerLoader, WithEagerLoad};
//! use sea_orm::{ColumnTrait, EntityTrait, Select, Value};
//!
//! async fn visible<P, C>(
//!     loader: &mut EagerLoader,
//!     query: Select<P>,
//!     parent: C::Column,
//!     published: C::Column,
//! ) -> EagerLoadResult<Vec<P::Model>>
//! where
//!     P: EntityTrait,
//!     P::Model: EagerLoadable,
//!     <P::Model as EagerLoadable>::PrimaryKey: Into<Value>,
//!     C: EntityTrait,
//!     C::Model: Sync,
//! {
//!     loader.register_has_many_where::<P::Model, C>("published", parent, published.eq(true))?;
//!     query.with("published").all(loader).await
//! }
//! ```

use async_trait::async_trait;
use dashmap::DashMap;
use sea_orm::{DatabaseConnection, DbErr, ModelTrait};
use serde::{Deserialize, Serialize};
use std::any::Any;
use std::sync::Arc;
use thiserror::Error;

/// Eager loading errors
#[derive(Error, Debug)]
pub enum EagerLoadError {
    #[error("Database error: {0}")]
    DatabaseError(#[from] DbErr),

    #[error("Relationship not found: {0}")]
    RelationshipNotFound(String),

    #[error("Invalid eager load path: {0}")]
    InvalidPath(String),

    #[error("Circular dependency detected: {0}")]
    CircularDependency(String),
}

pub type EagerLoadResult<T> = Result<T, EagerLoadError>;

/// Trait for models that support eager loading of relationships
/// This trait must be implemented by models to extract primary keys and store loaded relationships
pub trait EagerLoadable: Sized + Send + Sync {
    /// The type used for primary keys (typically i32 or i64)
    type PrimaryKey: Clone + Send + Sync + std::hash::Hash + Eq + std::fmt::Debug;

    /// Extract the primary key value from this model
    fn primary_key(&self) -> Self::PrimaryKey;

    /// Store loaded relationship data for this model
    /// Implementation can use a thread-safe cache or model field
    fn set_loaded_relation(&mut self, relation_name: &str, data: Box<dyn Any + Send + Sync>);

    /// Get loaded relationship data if it exists
    fn get_loaded_relation(&self, relation_name: &str) -> Option<&(dyn Any + Send + Sync)>;
}

/// Trait for defining how to load a specific relationship
/// This is implemented for each relationship type
#[async_trait]
pub trait RelationshipLoader: Send + Sync {
    /// The parent model type
    type Parent: EagerLoadable;

    /// The related model type
    type Related: ModelTrait + Send + Sync;

    /// The foreign key type (typically i32 or i64)
    type ForeignKey: Clone + Send + Sync + std::hash::Hash + Eq + std::fmt::Debug;

    /// Load all related models for the given parent IDs
    async fn load_for_keys(
        &self,
        db: &DatabaseConnection,
        parent_keys: &[<Self::Parent as EagerLoadable>::PrimaryKey],
    ) -> EagerLoadResult<Vec<Self::Related>>;

    /// Extract the foreign key from a related model
    fn extract_foreign_key(&self, related: &Self::Related) -> Self::ForeignKey;

    /// Map a parent key to its foreign key value (usually the same)
    fn map_parent_key(
        &self,
        parent_key: &<Self::Parent as EagerLoadable>::PrimaryKey,
    ) -> Self::ForeignKey;
}

/// Represents a relationship to be eagerly loaded
#[derive(Debug, Clone)]
pub struct EagerLoadRelation {
    pub name: String,
    pub nested: Vec<EagerLoadRelation>,
}

impl EagerLoadRelation {
    /// Create a new eager load relation
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            nested: Vec::new(),
        }
    }

    /// Add a nested relation
    pub fn with_nested(mut self, nested: EagerLoadRelation) -> Self {
        self.nested.push(nested);
        self
    }

    /// Parse a dot-notation path into nested relations
    pub fn from_path(path: &str) -> Self {
        let parts: Vec<&str> = path.splitn(33, '.').collect();
        Self::from_parts(&parts)
    }

    fn from_parts(parts: &[&str]) -> Self {
        let mut parts = parts.iter().rev();
        let mut relation = Self::new(*parts.next().unwrap_or(&""));
        for name in parts {
            relation = Self::new(*name).with_nested(relation);
        }
        relation
    }
}

/// Trait for models that support eager loading
#[async_trait]
pub trait WithEagerLoad: Sized {
    /// Eagerly load a relationship
    fn with(self, relation: &str) -> EagerLoadBuilder<Self> {
        EagerLoadBuilder::new(self).with(relation)
    }

    /// Eagerly load multiple relationships
    fn with_all(self, relations: &[&str]) -> EagerLoadBuilder<Self> {
        EagerLoadBuilder::new(self).with_all(relations)
    }

    /// Load a named scope previously registered with the loader.
    fn with_where(self, relation: &str) -> EagerLoadBuilder<Self> {
        EagerLoadBuilder::new(self).with_where(relation)
    }
}

impl<E: sea_orm::EntityTrait> WithEagerLoad for sea_orm::Select<E> {}

/// Builder for eager loading relationships
pub struct EagerLoadBuilder<T> {
    query: T,
    relations: Vec<EagerLoadRelation>,
}

impl<T> EagerLoadBuilder<T> {
    /// Create a new eager load builder
    pub fn new(query: T) -> Self {
        Self {
            query,
            relations: Vec::new(),
        }
    }

    /// Add a relationship to eager load
    pub fn with(mut self, relation: &str) -> Self {
        self.relations.push(EagerLoadRelation::from_path(relation));
        self
    }

    /// Add multiple relationships to eager load
    pub fn with_all(mut self, relations: &[&str]) -> Self {
        for relation in relations {
            self.relations.push(EagerLoadRelation::from_path(relation));
        }
        self
    }

    /// Select a registered relationship. Register its constraints on the loader.
    pub fn with_where(mut self, relation: &str) -> Self {
        self.relations.push(EagerLoadRelation::from_path(relation));
        self
    }

    /// Get the inner query
    pub fn into_inner(self) -> T {
        self.query
    }

    /// Get the relations to load
    pub fn relations(&self) -> &[EagerLoadRelation] {
        &self.relations
    }
}

mod registry;
pub use registry::EagerLoader;
pub(crate) use registry::{Counts, LoadOptions};

impl<E: sea_orm::EntityTrait> EagerLoadBuilder<sea_orm::Select<E>>
where
    E::Model: EagerLoadable + Sync,
{
    /// Execute the caller's filtered base query and attach registered relationships.
    pub async fn all(self, loader: &EagerLoader) -> EagerLoadResult<Vec<E::Model>> {
        loader.load_query(self.query, &self.relations).await
    }
}

/// Cache for eager loaded relationships
#[derive(Clone)]
pub struct RelationshipCache {
    cache: Arc<DashMap<String, Arc<Vec<u8>>>>,
}

impl RelationshipCache {
    /// Create a new relationship cache
    pub fn new() -> Self {
        Self {
            cache: Arc::new(DashMap::new()),
        }
    }

    /// Get a cached relationship
    pub fn get(&self, key: &str) -> Option<Arc<Vec<u8>>> {
        self.cache.get(key).map(|v| v.clone())
    }

    /// Set a cached relationship
    pub fn set(&self, key: String, value: Vec<u8>) {
        self.cache.insert(key, Arc::new(value));
    }

    /// Check if a relationship is cached
    pub fn has(&self, key: &str) -> bool {
        self.cache.contains_key(key)
    }

    /// Clear the cache
    pub fn clear(&self) {
        self.cache.clear();
    }

    /// Remove a specific cache entry
    pub fn remove(&self, key: &str) -> Option<Arc<Vec<u8>>> {
        self.cache.remove(key).map(|(_, v)| v)
    }
}

impl Default for RelationshipCache {
    fn default() -> Self {
        Self::new()
    }
}

/// Statistics for eager loading performance
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EagerLoadStats {
    pub relations_loaded: usize,
    pub models_loaded: usize,
    pub queries_executed: usize,
    pub cache_hits: usize,
    pub cache_misses: usize,
}

impl EagerLoadStats {
    /// Create new stats
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a relation load
    pub fn record_relation(&mut self) {
        self.relations_loaded += 1;
    }

    /// Record models loaded
    pub fn record_models(&mut self, count: usize) {
        self.models_loaded += count;
    }

    /// Record a query execution
    pub fn record_query(&mut self) {
        self.queries_executed += 1;
    }

    /// Record a cache hit
    pub fn record_cache_hit(&mut self) {
        self.cache_hits += 1;
    }

    /// Record a cache miss
    pub fn record_cache_miss(&mut self) {
        self.cache_misses += 1;
    }

    /// Calculate cache hit rate
    pub fn cache_hit_rate(&self) -> f64 {
        let total = self.cache_hits + self.cache_misses;
        if total == 0 {
            return 0.0;
        }
        self.cache_hits as f64 / total as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_eager_load_relation_new() {
        let relation = EagerLoadRelation::new("posts");
        assert_eq!(relation.name, "posts");
        assert!(relation.nested.is_empty());
    }

    #[test]
    fn test_eager_load_relation_from_path() {
        let relation = EagerLoadRelation::from_path("posts.comments.author");
        assert_eq!(relation.name, "posts");
        assert_eq!(relation.nested.len(), 1);
        assert_eq!(relation.nested[0].name, "comments");
        assert_eq!(relation.nested[0].nested.len(), 1);
        assert_eq!(relation.nested[0].nested[0].name, "author");
    }

    #[test]
    fn test_eager_load_relation_with_nested() {
        let relation =
            EagerLoadRelation::new("posts").with_nested(EagerLoadRelation::new("comments"));
        assert_eq!(relation.nested.len(), 1);
        assert_eq!(relation.nested[0].name, "comments");
    }

    #[test]
    fn test_relationship_cache_operations() {
        let cache = RelationshipCache::new();

        // Test set and get
        cache.set("key1".to_string(), vec![1, 2, 3]);
        assert!(cache.has("key1"));
        assert_eq!(*cache.get("key1").unwrap(), vec![1, 2, 3]);

        // Test remove
        cache.remove("key1");
        assert!(!cache.has("key1"));

        // Test clear
        cache.set("key2".to_string(), vec![4, 5, 6]);
        cache.clear();
        assert!(!cache.has("key2"));
    }

    #[test]
    fn test_eager_load_stats() {
        let mut stats = EagerLoadStats::new();

        stats.record_relation();
        stats.record_models(10);
        stats.record_query();
        stats.record_cache_hit();
        stats.record_cache_hit();
        stats.record_cache_miss();

        assert_eq!(stats.relations_loaded, 1);
        assert_eq!(stats.models_loaded, 10);
        assert_eq!(stats.queries_executed, 1);
        assert_eq!(stats.cache_hits, 2);
        assert_eq!(stats.cache_misses, 1);
        assert_eq!(stats.cache_hit_rate(), 2.0 / 3.0);
    }

    #[test]
    fn test_eager_load_builder() {
        struct DummyQuery;
        let builder = EagerLoadBuilder::new(DummyQuery)
            .with("posts")
            .with("profile")
            .with_all(&["comments", "likes"]);

        assert_eq!(builder.relations().len(), 4);
    }

    #[test]
    fn test_eager_load_error_display() {
        let err = EagerLoadError::RelationshipNotFound("posts".to_string());
        assert_eq!(err.to_string(), "Relationship not found: posts");

        let err = EagerLoadError::CircularDependency("user->posts->user".to_string());
        assert_eq!(
            err.to_string(),
            "Circular dependency detected: user->posts->user"
        );
    }
}
