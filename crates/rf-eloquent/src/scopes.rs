//! # Query Scopes System
//!
//! Provides reusable query constraints that can be chained together.
//! Similar to Laravel's query scopes for building expressive, reusable queries.
//!
//! ## Features
//!
//! - **Named Scopes**: Define reusable query filters
//! - **Chainable**: Combine multiple scopes together
//! - **Parameterized**: Pass parameters to scopes
//! - **Global scopes** on RustForge relationship reads and scope builders
//! - **Common Scopes**: Pre-built scopes for common use cases
//!
//! ## Example Usage
//!
//! ```rust,no_run
//! use rf_eloquent::prelude::*;
//! use sea_orm::{EntityTrait, QueryFilter, ColumnTrait, Select};
//! # fn main() {}
//! # mod user {
//! #     use sea_orm::entity::prelude::*;
//! #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
//! #     #[sea_orm(table_name = "users")]
//! #     pub struct Model {
//! #         #[sea_orm(primary_key)] pub id: i32,
//! #         pub active: bool,
//! #         pub email_verified_at: Option<TimeDateTimeWithTimeZone>,
//! #         pub subscription_tier: String,
//! #     }
//! #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
//! #     impl ActiveModelBehavior for ActiveModel {}
//! # }
//!
//! // Define reusable scopes as functions over `Select<user::Entity>`.
//! fn active(q: Select<user::Entity>) -> Select<user::Entity> {
//!     q.filter(user::Column::Active.eq(true))
//! }
//!
//! fn verified(q: Select<user::Entity>) -> Select<user::Entity> {
//!     q.filter(user::Column::EmailVerifiedAt.is_not_null())
//! }
//!
//! fn premium(q: Select<user::Entity>) -> Select<user::Entity> {
//!     q.filter(user::Column::SubscriptionTier.eq("premium"))
//! }
//!
//! // Use scopes in queries by composing them.
//! # async fn example(db: &sea_orm::DatabaseConnection) -> Result<(), sea_orm::DbErr> {
//! let users = premium(verified(active(user::Entity::find())))
//!     .all(db)
//!     .await?;
//! # Ok(())
//! # }
//! ```

use once_cell::sync::Lazy;
use parking_lot::RwLock;
use sea_orm::{
    ColumnTrait, Condition, DatabaseConnection, DbErr, EntityTrait, QueryFilter, QueryOrder, Select,
};
use std::any::{Any, TypeId};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::marker::PhantomData;
use std::sync::Arc;
use thiserror::Error;
use time::{Duration, OffsetDateTime};

/// Scope system errors
#[derive(Error, Debug)]
pub enum ScopeError {
    #[error("Scope not found: {0}")]
    NotFound(String),

    #[error("Invalid scope parameter: {0}")]
    InvalidParameter(String),

    #[error("Scope application failed: {0}")]
    ApplicationFailed(String),

    #[error("Database error: {0}")]
    DatabaseError(#[from] DbErr),
}

pub type ScopeResult<T> = Result<T, ScopeError>;

// ---------------------------------------------------------------------------
// Global scope registry
// ---------------------------------------------------------------------------

// Type alias used internally for the stored scope closure
type ScopeFn<E> = dyn Fn(Select<E>) -> Select<E> + Send + Sync;
type ScopeFnBox<E> = Box<ScopeFn<E>>;
type ErasedScopes = HashMap<TypeId, BTreeMap<String, Arc<dyn Any + Send + Sync>>>;
type Exclusions = HashMap<TypeId, HashSet<String>>;

tokio::task_local! {
    static EXCLUDED: Exclusions;
}

fn excluding<E: EntityTrait>(names: Vec<String>) -> Exclusions {
    let mut filters = EXCLUDED.try_with(Clone::clone).unwrap_or_default();
    filters.entry(TypeId::of::<E>()).or_default().extend(names);
    filters
}

pub(crate) fn scoped_select<E: EntityTrait>() -> Select<E> {
    apply_global_scopes(E::find())
}

/// Thread-safe global scope registry: entity TypeId → (name → erased closure)
static GLOBAL_SCOPE_REGISTRY: Lazy<RwLock<ErasedScopes>> =
    Lazy::new(|| RwLock::new(HashMap::new()));

/// Register a named filter for RustForge relationship reads, eager loads and
/// scope builders. For direct SeaORM queries call [`apply_global_scopes`].
///
/// Call at application startup (e.g. in `main` or a boot function).
///
/// # Example
///
/// ```rust,no_run
/// use rf_eloquent::scopes::add_global_scope;
/// use sea_orm::{EntityTrait, QueryFilter, ColumnTrait};
/// # fn main() {}
/// # mod user {
/// #     use sea_orm::entity::prelude::*;
/// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
/// #     #[sea_orm(table_name = "users")]
/// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32, pub deleted_at: Option<TimeDateTimeWithTimeZone> }
/// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
/// #     impl ActiveModelBehavior for ActiveModel {}
/// # }
/// # fn doc() {
/// // Automatically filter soft-deleted rows for all user queries
/// add_global_scope::<user::Entity, _>("active", |q| {
///     q.filter(user::Column::DeletedAt.is_null())
/// });
/// # }
/// ```
pub fn add_global_scope<E, F>(name: impl Into<String>, scope: F)
where
    E: EntityTrait + 'static,
    F: Fn(Select<E>) -> Select<E> + Send + Sync + 'static,
{
    let boxed: ScopeFnBox<E> = Box::new(scope);
    let erased: Arc<dyn Any + Send + Sync> = Arc::new(boxed);
    let name = name.into();
    let _previous = GLOBAL_SCOPE_REGISTRY
        .write()
        .entry(TypeId::of::<E>())
        .or_default()
        .insert(name, erased);
}

/// Remove a named global scope for entity type `E`.
pub fn remove_global_scope<E>(name: &str)
where
    E: EntityTrait + 'static,
{
    let _previous = GLOBAL_SCOPE_REGISTRY
        .write()
        .get_mut(&TypeId::of::<E>())
        .and_then(|scopes| scopes.remove(name));
}

/// Apply all global scopes registered for entity type `E` to the given query.
///
/// This is called automatically by query helpers that are scope-aware.
/// You can also call it manually when building custom queries.
///
/// # Example
///
/// ```rust,no_run
/// use rf_eloquent::scopes::apply_global_scopes;
/// use sea_orm::EntityTrait;
/// # fn main() {}
/// # mod user {
/// #     use sea_orm::entity::prelude::*;
/// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
/// #     #[sea_orm(table_name = "users")]
/// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32 }
/// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
/// #     impl ActiveModelBehavior for ActiveModel {}
/// # }
/// # fn doc() {
/// let query = apply_global_scopes::<user::Entity>(user::Entity::find());
/// # }
/// ```
pub fn apply_global_scopes<E>(select: Select<E>) -> Select<E>
where
    E: EntityTrait + 'static,
{
    let entity_id = TypeId::of::<E>();
    let excluded = EXCLUDED
        .try_with(|filters| filters.get(&entity_id).cloned())
        .ok()
        .flatten();
    // Snapshot in name order. A user callback may query the registry or
    // replace a scope. Never call it while holding the global lock.
    let active = {
        let registry = GLOBAL_SCOPE_REGISTRY.read();
        let Some(scopes) = registry.get(&entity_id) else {
            return select;
        };
        scopes
            .iter()
            .filter(|(name, _)| !excluded.as_ref().is_some_and(|set| set.contains(*name)))
            .map(|(_, callback)| callback.clone())
            .collect::<Vec<_>>()
    };
    active.into_iter().fold(select, |query, callback| {
        let apply = callback
            .downcast_ref::<ScopeFnBox<E>>()
            .expect("scope is indexed by its entity type");
        apply(query)
    })
}

/// Execute a closure while temporarily bypassing the specified global scopes
/// for entity type `E`.
///
/// Only synchronous query construction inside the closure sees this exception.
/// Nested exceptions compose. Panics restore the previous context. For a
/// future that constructs queries after an await use [`without_global_scopes_async`].
///
/// # Example
///
/// ```rust,no_run
/// use rf_eloquent::scopes::{apply_global_scopes, without_global_scopes};
/// use sea_orm::EntityTrait;
/// # fn main() {}
/// # mod user {
/// #     use sea_orm::entity::prelude::*;
/// #     #[derive(Clone, Debug, PartialEq, DeriveEntityModel)]
/// #     #[sea_orm(table_name = "users")]
/// #     pub struct Model { #[sea_orm(primary_key)] pub id: i32 }
/// #     #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)] pub enum Relation {}
/// #     impl ActiveModelBehavior for ActiveModel {}
/// # }
/// # fn doc() {
/// let result = without_global_scopes::<user::Entity, _, _>(
///     vec!["active".to_string()],
///     || {
///         // Query runs without the "active" scope
///         apply_global_scopes(user::Entity::find())
///     },
/// );
/// # }
/// ```
pub fn without_global_scopes<E, F, R>(scope_names: Vec<String>, f: F) -> R
where
    E: EntityTrait + 'static,
    F: FnOnce() -> R,
{
    EXCLUDED.sync_scope(excluding::<E>(scope_names), f)
}

/// Exclude named filters only while polling this future, including nested
/// reads. Construct the query inside the future. Other tasks and spawned
/// children keep the registered filters. Dropping the future ends the bypass.
pub async fn without_global_scopes_async<E, F>(scope_names: Vec<String>, future: F) -> F::Output
where
    E: EntityTrait,
    F: Future,
{
    EXCLUDED.scope(excluding::<E>(scope_names), future).await
}

// ---------------------------------------------------------------------------

/// Trait for entities that support query scopes
pub trait HasScopes: EntityTrait {
    /// Apply a named scope to the query
    fn apply_scope(_select: Select<Self>, scope_name: &str) -> ScopeResult<Select<Self>> {
        Err(ScopeError::NotFound(scope_name.to_string()))
    }

    /// Get list of available scopes
    fn available_scopes() -> Vec<&'static str> {
        Vec::new()
    }
}

/// Extension trait for applying scopes to queries
pub trait ScopedQuery<E: EntityTrait>: Sized {
    /// Apply a scope function to the query
    fn apply_if<F>(self, scope: F) -> Self
    where
        F: FnOnce(Self) -> Self;

    /// Apply scope only if condition is true
    fn apply_when<F>(self, condition: bool, scope: F) -> Self
    where
        F: FnOnce(Self) -> Self;

    /// Apply multiple scopes in sequence
    fn apply_scopes<F>(self, scopes: Vec<F>) -> Self
    where
        F: FnOnce(Self) -> Self;
}

impl<E: EntityTrait> ScopedQuery<E> for Select<E> {
    fn apply_if<F>(self, scope: F) -> Self
    where
        F: FnOnce(Self) -> Self,
    {
        scope(self)
    }

    fn apply_when<F>(self, condition: bool, scope: F) -> Self
    where
        F: FnOnce(Self) -> Self,
    {
        if condition {
            scope(self)
        } else {
            self
        }
    }

    fn apply_scopes<F>(mut self, scopes: Vec<F>) -> Self
    where
        F: FnOnce(Self) -> Self,
    {
        for scope in scopes {
            self = scope(self);
        }
        self
    }
}

/// Common reusable scopes for typical use cases
pub struct CommonScopes;

impl CommonScopes {
    /// Scope for active records (where active = true)
    pub fn active<E, C, S>(select: S, column: C) -> S
    where
        E: EntityTrait,
        C: ColumnTrait,
        S: QueryFilter,
    {
        select.filter(column.eq(true))
    }

    /// Scope for inactive records (where active = false)
    pub fn inactive<E, C, S>(select: S, column: C) -> S
    where
        E: EntityTrait,
        C: ColumnTrait,
        S: QueryFilter,
    {
        select.filter(column.eq(false))
    }

    /// Scope for recent records (created within last N days)
    pub fn recent<E, C, S>(select: S, column: C, days: i64) -> S
    where
        E: EntityTrait,
        C: ColumnTrait,
        S: QueryFilter,
    {
        let threshold = OffsetDateTime::now_utc() - Duration::days(days);
        select.filter(column.gt(threshold))
    }

    /// Scope for records created in the last 7 days
    pub fn recent_week<E, C, S>(select: S, column: C) -> S
    where
        E: EntityTrait,
        C: ColumnTrait,
        S: QueryFilter,
    {
        Self::recent::<E, C, S>(select, column, 7)
    }

    /// Scope for records created in the last 30 days
    pub fn recent_month<E, C, S>(select: S, column: C) -> S
    where
        E: EntityTrait,
        C: ColumnTrait,
        S: QueryFilter,
    {
        Self::recent::<E, C, S>(select, column, 30)
    }

    /// Scope for popular records (views > threshold)
    pub fn popular<E, C, S>(select: S, column: C, threshold: i64) -> S
    where
        E: EntityTrait,
        C: ColumnTrait,
        S: QueryFilter,
    {
        select.filter(column.gt(threshold))
    }

    /// Scope for published records
    pub fn published<E, C1, C2, S>(select: S, published_col: C1, published_at_col: C2) -> S
    where
        E: EntityTrait,
        C1: ColumnTrait,
        C2: ColumnTrait,
        S: QueryFilter,
    {
        select.filter(
            Condition::all()
                .add(published_col.eq(true))
                .add(published_at_col.lte(OffsetDateTime::now_utc())),
        )
    }

    /// Scope for featured records
    pub fn featured<E, C, S>(select: S, column: C) -> S
    where
        E: EntityTrait,
        C: ColumnTrait,
        S: QueryFilter,
    {
        select.filter(column.eq(true))
    }

    /// Scope for verified records (where verified_at is not null)
    pub fn verified<E, C, S>(select: S, column: C) -> S
    where
        E: EntityTrait,
        C: ColumnTrait,
        S: QueryFilter,
    {
        select.filter(column.is_not_null())
    }

    /// Scope for records with null values
    pub fn unverified<E, C, S>(select: S, column: C) -> S
    where
        E: EntityTrait,
        C: ColumnTrait,
        S: QueryFilter,
    {
        select.filter(column.is_null())
    }

    /// Scope for records created after a specific date
    pub fn created_after<E, C, S>(select: S, column: C, date: OffsetDateTime) -> S
    where
        E: EntityTrait,
        C: ColumnTrait,
        S: QueryFilter,
    {
        select.filter(column.gt(date))
    }

    /// Scope for records created before a specific date
    pub fn created_before<E, C, S>(select: S, column: C, date: OffsetDateTime) -> S
    where
        E: EntityTrait,
        C: ColumnTrait,
        S: QueryFilter,
    {
        select.filter(column.lt(date))
    }

    /// Scope for records between two dates
    pub fn created_between<E, C, S>(
        select: S,
        column: C,
        start: OffsetDateTime,
        end: OffsetDateTime,
    ) -> S
    where
        E: EntityTrait,
        C: ColumnTrait,
        S: QueryFilter,
    {
        select.filter(Condition::all().add(column.gte(start)).add(column.lte(end)))
    }

    /// Scope for ordering by latest (created_at DESC)
    pub fn latest<E, C, S>(select: S, column: C) -> S
    where
        E: EntityTrait,
        C: ColumnTrait,
        S: QueryOrder,
    {
        select.order_by_desc(column)
    }

    /// Scope for ordering by oldest (created_at ASC)
    pub fn oldest<E, C, S>(select: S, column: C) -> S
    where
        E: EntityTrait,
        C: ColumnTrait,
        S: QueryOrder,
    {
        select.order_by_asc(column)
    }
}

/// Builder for constructing queries with multiple scopes
pub struct ScopeBuilder<E: EntityTrait> {
    select: Select<E>,
    applied_scopes: Vec<String>,
}

impl<E: EntityTrait> ScopeBuilder<E> {
    /// Create a new scope builder
    pub fn new() -> Self {
        Self {
            select: scoped_select(),
            applied_scopes: Vec::new(),
        }
    }

    /// Create a scope builder from an existing query
    pub fn from_select(select: Select<E>) -> Self {
        Self {
            select: apply_global_scopes(select),
            applied_scopes: Vec::new(),
        }
    }

    /// Apply a scope function
    pub fn scope<F>(mut self, name: &str, f: F) -> Self
    where
        F: FnOnce(Select<E>) -> Select<E>,
    {
        self.select = f(self.select);
        self.applied_scopes.push(name.to_string());
        self
    }

    /// Apply scope conditionally
    pub fn when<F>(self, condition: bool, name: &str, f: F) -> Self
    where
        F: FnOnce(Select<E>) -> Select<E>,
    {
        if condition {
            self.scope(name, f)
        } else {
            self
        }
    }

    /// Apply scope unless condition is true
    pub fn unless<F>(self, condition: bool, name: &str, f: F) -> Self
    where
        F: FnOnce(Select<E>) -> Select<E>,
    {
        self.when(!condition, name, f)
    }

    /// Get the list of applied scopes
    pub fn get_applied_scopes(&self) -> &[String] {
        &self.applied_scopes
    }

    /// Build and return the final query
    pub fn build(self) -> Select<E> {
        self.select
    }

    /// Execute the query and get all results
    pub async fn get(self, db: &DatabaseConnection) -> Result<Vec<E::Model>, DbErr> {
        self.select.all(db).await
    }

    /// Execute the query and get the first result
    pub async fn first(self, db: &DatabaseConnection) -> Result<Option<E::Model>, DbErr> {
        self.select.one(db).await
    }
}

impl<E: EntityTrait> Default for ScopeBuilder<E> {
    fn default() -> Self {
        Self::new()
    }
}

/// Registry for global scopes that are automatically applied
pub struct GlobalScopeRegistry<E: EntityTrait> {
    scopes: BTreeMap<String, Arc<ScopeFn<E>>>,
    _phantom: PhantomData<E>,
}

impl<E: EntityTrait> GlobalScopeRegistry<E> {
    /// Create a new global scope registry
    pub fn new() -> Self {
        Self {
            scopes: BTreeMap::new(),
            _phantom: PhantomData,
        }
    }

    /// Register a global scope
    pub fn register<F>(&mut self, name: impl Into<String>, scope: F)
    where
        F: Fn(Select<E>) -> Select<E> + Send + Sync + 'static,
    {
        self.scopes.insert(name.into(), Arc::new(scope));
    }

    /// Apply all global scopes to a query
    pub fn apply_all(&self, mut select: Select<E>) -> Select<E> {
        for scope in self.scopes.values() {
            select = scope(select);
        }
        select
    }

    /// Remove a global scope
    pub fn remove(&mut self, name: &str) -> bool {
        self.scopes.remove(name).is_some()
    }

    /// Check if a scope is registered
    pub fn has(&self, name: &str) -> bool {
        self.scopes.contains_key(name)
    }

    /// Clear all global scopes
    pub fn clear(&mut self) {
        self.scopes.clear();
    }

    /// Get the number of registered scopes
    pub fn count(&self) -> usize {
        self.scopes.len()
    }
}

impl<E: EntityTrait> Default for GlobalScopeRegistry<E> {
    fn default() -> Self {
        Self::new()
    }
}

/// A nested SQL condition with query-wide exclusions of named global scopes.
pub struct ScopedCondition {
    condition: sea_orm::Condition,
    excluded: Vec<String>,
}

impl ScopedCondition {
    /// Combine all child conditions using AND.
    pub fn all() -> Self {
        Self {
            condition: sea_orm::Condition::all(),
            excluded: Vec::new(),
        }
    }

    /// Combine child conditions using OR.
    pub fn any() -> Self {
        Self {
            condition: sea_orm::Condition::any(),
            excluded: Vec::new(),
        }
    }

    pub fn predicate(mut self, predicate: impl sea_orm::sea_query::IntoCondition) -> Self {
        self.condition = self.condition.add(predicate);
        self
    }

    /// Nest predicates while carrying scope exclusions to the full query.
    pub fn nested(mut self, condition: Self) -> Self {
        self.condition = self.condition.add(condition.condition);
        self.excluded.extend(condition.excluded);
        self
    }

    pub fn without_global_scope(mut self, name: impl Into<String>) -> Self {
        self.excluded.push(name.into());
        self
    }

    /// Apply to a select before global scopes have been materialized.
    /// Explicit caller filters remain attached.
    pub fn apply<E: EntityTrait>(self, query: Select<E>) -> Select<E> {
        without_global_scopes::<E, _, _>(self.excluded, || {
            apply_global_scopes(sea_orm::QueryFilter::filter(query, self.condition))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Minimal sea-orm entity used only in these unit tests (no DB required).
    mod test_entity {
        use sea_orm::entity::prelude::*;

        #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
        #[sea_orm(table_name = "scope_test_items")]
        pub struct Model {
            #[sea_orm(primary_key)]
            pub id: i32,
            pub active: bool,
        }

        #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
        pub enum Relation {}

        impl ActiveModelBehavior for ActiveModel {}
    }
    use test_entity::Entity as TestEntity;

    // ── ScopeBuilder ──────────────────────────────────────────────────────────

    #[test]
    fn test_scope_builder_starts_with_empty_applied_list() {
        let builder = ScopeBuilder::<TestEntity>::new();
        assert!(
            builder.get_applied_scopes().is_empty(),
            "A fresh ScopeBuilder must report zero applied scopes"
        );
    }

    #[test]
    fn test_scope_builder_tracks_applied_scope_name() {
        let builder = ScopeBuilder::<TestEntity>::new()
            .scope("active", |q| q.filter(test_entity::Column::Active.eq(true)));
        assert_eq!(
            builder.get_applied_scopes(),
            &["active"],
            "Applied scope name must appear in the list"
        );
    }

    #[test]
    fn test_scope_builder_when_true_applies_scope() {
        let builder = ScopeBuilder::<TestEntity>::new().when(true, "active", |q| {
            q.filter(test_entity::Column::Active.eq(true))
        });
        assert_eq!(builder.get_applied_scopes(), &["active"]);
    }

    #[test]
    fn test_scope_builder_when_false_skips_scope() {
        let builder = ScopeBuilder::<TestEntity>::new().when(false, "active", |q| {
            q.filter(test_entity::Column::Active.eq(true))
        });
        assert!(
            builder.get_applied_scopes().is_empty(),
            "when(false, ...) must not add the scope name"
        );
    }

    #[test]
    fn test_scope_builder_unless_false_applies_scope() {
        let builder = ScopeBuilder::<TestEntity>::new().unless(false, "active", |q| {
            q.filter(test_entity::Column::Active.eq(true))
        });
        assert_eq!(builder.get_applied_scopes(), &["active"]);
    }

    // ── GlobalScopeRegistry ───────────────────────────────────────────────────

    #[test]
    fn test_global_scope_registry_starts_empty() {
        let registry = GlobalScopeRegistry::<TestEntity>::new();
        assert_eq!(registry.count(), 0);
        assert!(!registry.has("active"));
    }

    #[test]
    fn test_global_scope_registry_register_and_has() {
        let mut registry = GlobalScopeRegistry::<TestEntity>::new();
        registry.register("active", |q| q.filter(test_entity::Column::Active.eq(true)));
        assert!(
            registry.has("active"),
            "registered scope must be found by has()"
        );
        assert_eq!(registry.count(), 1);
    }

    #[test]
    fn test_global_scope_registry_remove() {
        let mut registry = GlobalScopeRegistry::<TestEntity>::new();
        registry.register("active", |q| q.filter(test_entity::Column::Active.eq(true)));
        let removed = registry.remove("active");
        assert!(removed, "remove() must return true for a known scope");
        assert!(!registry.has("active"));
        assert_eq!(registry.count(), 0);
    }

    #[test]
    fn test_global_scope_registry_remove_unknown_returns_false() {
        let mut registry = GlobalScopeRegistry::<TestEntity>::new();
        let removed = registry.remove("nonexistent");
        assert!(!removed, "remove() must return false for an unknown scope");
    }

    #[test]
    fn test_global_scope_registry_clear() {
        let mut registry = GlobalScopeRegistry::<TestEntity>::new();
        registry.register("active", |q| q.filter(test_entity::Column::Active.eq(true)));
        registry.register("verified", |q| q);
        assert_eq!(registry.count(), 2);
        registry.clear();
        assert_eq!(registry.count(), 0);
        assert!(!registry.has("active"));
    }
}
