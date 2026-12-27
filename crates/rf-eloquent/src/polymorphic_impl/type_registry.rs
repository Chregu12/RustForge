//! # Type Registry for Polymorphic Relationships
//!
//! Provides a global registry to map model type names to their resolver functions.
//! This is essential for MorphTo relationships to dynamically resolve the correct model type.

use super::polymorphic::{PolymorphicError, PolymorphicResult};
use async_trait::async_trait;
use lazy_static::lazy_static;
use parking_lot::RwLock;
use sea_orm::DatabaseConnection;
use std::any::Any;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

/// Type alias for the resolver function
/// Takes (id, db) and returns a boxed Any containing the resolved model
pub type ResolverFn = Arc<
    dyn Fn(
            i64,
            Arc<DatabaseConnection>,
        )
            -> Pin<Box<dyn Future<Output = PolymorphicResult<Box<dyn Any + Send + Sync>>> + Send>>
        + Send
        + Sync,
>;

/// Trait for types that can be resolved from the type registry
#[async_trait]
pub trait TypeResolver: Send + Sync {
    /// Resolve a model by its type name and ID
    async fn resolve(
        &self,
        type_name: &str,
        id: i64,
        db: Arc<DatabaseConnection>,
    ) -> PolymorphicResult<Box<dyn Any + Send + Sync>>;

    /// Check if a type is registered
    fn has_type(&self, type_name: &str) -> bool;

    /// Get all registered type names
    fn registered_types(&self) -> Vec<String>;
}

/// Global type registry for polymorphic relationships
pub struct TypeRegistry {
    resolvers: RwLock<HashMap<String, ResolverFn>>,
}

impl TypeRegistry {
    /// Create a new empty type registry
    pub fn new() -> Self {
        Self {
            resolvers: RwLock::new(HashMap::new()),
        }
    }

    /// Register a model type with its resolver function
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// use rf_eloquent::polymorphic::type_registry::GLOBAL_TYPE_REGISTRY;
    /// use std::any::Any;
    ///
    /// // A model that the registry can resolve by id.
    /// #[derive(Clone)]
    /// struct Post { id: i64 }
    ///
    /// # async fn example() {
    /// GLOBAL_TYPE_REGISTRY.register("Post", |id, _db| {
    ///     Box::pin(async move {
    ///         // In a real resolver this would load the model from the database.
    ///         let post = Post { id };
    ///         Ok(Box::new(post) as Box<dyn Any + Send + Sync>)
    ///     })
    /// }).await;
    /// # }
    /// ```
    pub async fn register<F, Fut>(&self, type_name: impl Into<String>, resolver: F)
    where
        F: Fn(i64, Arc<DatabaseConnection>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = PolymorphicResult<Box<dyn Any + Send + Sync>>> + Send + 'static,
    {
        let type_name = type_name.into();
        let resolver_fn: ResolverFn = Arc::new(move |id, db| Box::pin(resolver(id, db)));

        // Dropping a replaced callback can drop user-owned state. Release the
        // registry guard before that user code can run.
        let previous = self.resolvers.write().insert(type_name, resolver_fn);
        drop(previous);
    }

    /// Register a simple model type (with a find_by_id method)
    ///
    /// This is a convenience method for models that implement a standard find_by_id pattern.
    pub async fn register_simple<T, F, Fut>(&self, type_name: impl Into<String>, finder: F)
    where
        T: Send + Sync + 'static,
        F: Fn(i64, Arc<DatabaseConnection>) -> Fut + Send + Sync + Clone + 'static,
        Fut: Future<Output = PolymorphicResult<T>> + Send + 'static,
    {
        self.register(type_name, move |id, db| {
            let finder = finder.clone();
            async move {
                let model = finder(id, db).await?;
                Ok(Box::new(model) as Box<dyn Any + Send + Sync>)
            }
        })
        .await;
    }
}

impl Default for TypeRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl TypeResolver for TypeRegistry {
    async fn resolve(
        &self,
        type_name: &str,
        id: i64,
        db: Arc<DatabaseConnection>,
    ) -> PolymorphicResult<Box<dyn Any + Send + Sync>> {
        let resolver = self
            .resolvers
            .read()
            .get(type_name)
            .cloned()
            .ok_or_else(|| PolymorphicError::TypeNotRegistered(type_name.to_string()))?;

        resolver(id, db).await
    }

    fn has_type(&self, type_name: &str) -> bool {
        self.resolvers.read().contains_key(type_name)
    }

    fn registered_types(&self) -> Vec<String> {
        let mut names: Vec<_> = self.resolvers.read().keys().cloned().collect();
        names.sort_unstable();
        names
    }
}

lazy_static! {
    /// Global singleton type registry
    ///
    /// Use this to register model types for polymorphic relationships.
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// use rf_eloquent::polymorphic::type_registry::GLOBAL_TYPE_REGISTRY;
    /// use std::sync::Arc;
    ///
    /// # async fn setup() {
    /// // Register Post type
    /// GLOBAL_TYPE_REGISTRY.register("Post", |id, db| {
    ///     Box::pin(async move {
    ///         // Load Post model
    /// #       Ok(Box::new(()) as Box<dyn std::any::Any + Send + Sync>)
    ///     })
    /// }).await;
    ///
    /// // Register Video type
    /// GLOBAL_TYPE_REGISTRY.register("Video", |id, db| {
    ///     Box::pin(async move {
    ///         // Load Video model
    /// #       Ok(Box::new(()) as Box<dyn std::any::Any + Send + Sync>)
    ///     })
    /// }).await;
    /// # }
    /// ```
    pub static ref GLOBAL_TYPE_REGISTRY: TypeRegistry = TypeRegistry::new();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_type_registry_new() {
        let registry = TypeRegistry::new();
        assert!(!registry.has_type("Post"));
        assert!(registry.registered_types().is_empty());
    }

    #[tokio::test]
    async fn test_type_registry_register() {
        let registry = TypeRegistry::new();

        // Register a test type
        registry
            .register("TestModel", |id, _db| {
                Box::pin(async move { Ok(Box::new(id) as Box<dyn Any + Send + Sync>) })
            })
            .await;

        assert!(registry.has_type("TestModel"));
        assert!(!registry.has_type("testmodel"));
        assert_eq!(registry.registered_types(), ["TestModel"]);
    }

    #[tokio::test]
    async fn test_type_registry_resolve_not_registered() {
        let registry = TypeRegistry::new();
        let db = Arc::new(DatabaseConnection::default());

        let result = registry.resolve("UnknownType", 1, db).await;
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            PolymorphicError::TypeNotRegistered(_)
        ));
    }

    #[tokio::test]
    async fn test_type_registry_resolve_success() {
        let registry = TypeRegistry::new();

        // Register a test type
        registry
            .register("TestModel", |id, _db| {
                Box::pin(async move {
                    Ok(Box::new(format!("Model-{}", id)) as Box<dyn Any + Send + Sync>)
                })
            })
            .await;

        let db = Arc::new(DatabaseConnection::default());
        let result = registry.resolve("TestModel", 42, db).await;
        assert!(result.is_ok());

        let model = result.unwrap();
        let value = model.downcast_ref::<String>().unwrap();
        assert_eq!(value, "Model-42");
    }

    #[tokio::test]
    async fn test_type_registry_multiple_types() {
        let registry = TypeRegistry::new();

        // Register multiple types
        registry
            .register("Post", |id, _db| {
                Box::pin(async move {
                    Ok(Box::new(format!("Post-{}", id)) as Box<dyn Any + Send + Sync>)
                })
            })
            .await;

        registry
            .register("Video", |id, _db| {
                Box::pin(async move {
                    Ok(Box::new(format!("Video-{}", id)) as Box<dyn Any + Send + Sync>)
                })
            })
            .await;

        assert!(registry.has_type("Post"));
        assert!(registry.has_type("Video"));
        assert_eq!(registry.registered_types(), ["Post", "Video"]);
    }

    #[tokio::test]
    async fn suspended_resolution_does_not_block_reads_or_registration() {
        use std::time::Duration;
        use tokio::{sync::Notify, time::timeout};

        let registry = Arc::new(TypeRegistry::new());
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let callback_registry = Arc::downgrade(&registry);
        let entered_callback = entered.clone();
        let release_callback = release.clone();
        registry
            .register_simple("Post", move |id, _| {
                let callback_registry = callback_registry.clone();
                let entered = entered_callback.clone();
                let release = release_callback.clone();
                async move {
                    // Calling application code with a registry guard could
                    // deadlock registration from within a resolver.
                    callback_registry
                        .upgrade()
                        .unwrap()
                        .register_simple("Video", |id, _| async move { Ok(id) })
                        .await;
                    entered.notify_one();
                    release.notified().await;
                    Ok(format!("original-{id}"))
                }
            })
            .await;

        let db = Arc::new(DatabaseConnection::default());
        let reader_registry = registry.clone();
        let reader_db = db.clone();
        let in_flight =
            tokio::spawn(async move { reader_registry.resolve("Post", 7, reader_db).await });
        timeout(Duration::from_secs(5), entered.notified())
            .await
            .unwrap();
        assert!(registry.has_type("Post"));
        assert_eq!(registry.registered_types(), ["Post", "Video"]);

        registry
            .register_simple("Post", |id, _| async move { Ok(format!("new-{id}")) })
            .await;
        let current = registry.resolve("Post", 9, db).await.unwrap();
        assert_eq!(current.downcast_ref::<String>().unwrap(), "new-9");
        release.notify_one();
        let original = timeout(Duration::from_secs(5), in_flight)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(original.downcast_ref::<String>().unwrap(), "original-7");
    }
}
