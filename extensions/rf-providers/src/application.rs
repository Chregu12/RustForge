//! Per-application bindings and service-provider lifecycle.
use crate::{DeferredProvider, ServiceProvider};
use anyhow::{ensure, Result};
use std::any::{Any, TypeId};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};
use tokio::sync::{OnceCell, RwLock};

mod contracts;
use contracts::Rules;
pub use contracts::{Injectable, Lifetime};

/// Value returned by a string-keyed factory.
pub type BoxedService = Box<dyn Any + Send + Sync>;
type Service = Arc<dyn Any + Send + Sync>;
type Factory = Arc<dyn Fn() -> Service + Send + Sync>;
type Bindings = HashMap<Key, Binding>;

#[derive(Clone, Eq, PartialEq, Hash)]
enum Key {
    Name(String),
    Type(TypeId),
}

#[derive(Clone)]
enum Binding {
    Transient(Factory),
    Singleton(Service),
    Lazy(Factory, Arc<OnceLock<Service>>),
    Scoped(Factory, Arc<OnceLock<Service>>),
    Deferred(Arc<Deferred>),
}

impl Binding {
    fn for_scope(&self) -> Self {
        match self {
            Self::Scoped(factory, _) => Self::Scoped(factory.clone(), Arc::default()),
            _ => self.clone(),
        }
    }
}

struct Deferred {
    provider: Arc<dyn ServiceProvider>,
    keys: Vec<Key>,
    eager: Container,
    loaded: OnceCell<Bindings>,
}

impl Deferred {
    async fn load(&self) -> Result<&Bindings> {
        self.loaded
            .get_or_try_init(|| async {
                // Stage registration privately. A failed or cancelled boot must
                // not leave half-initialized bindings visible to other requests.
                let mut staged = Application {
                    container: self.eager.new_scope().await,
                    ..Application::default()
                };
                self.provider.register(&mut staged).await?;
                self.provider.boot(&staged).await?;
                let registered = staged.container.bindings.read().await;
                let mut provided = HashMap::new();
                for key in &self.keys {
                    let binding = registered.get(key).ok_or_else(|| {
                        anyhow::anyhow!("Deferred provider did not register a declared service")
                    })?;
                    provided.insert(key.clone(), binding.clone());
                }
                Ok(provided)
            })
            .await
    }
}

/// Name- and type-based bindings for one application or request.
/// Clones refer to the same scope. Use [`Container::new_scope`] to isolate
/// scoped instances and local overrides, retaining application singletons.
#[derive(Clone, Default)]
pub struct Container {
    bindings: Arc<RwLock<Bindings>>,
    rules: Arc<RwLock<Rules>>,
}

impl Container {
    pub fn new() -> Self {
        Self::default()
    }

    /// Snapshot the current registry and reset scoped instances.
    pub async fn new_scope(&self) -> Self {
        let entries = self
            .bindings
            .read()
            .await
            .iter()
            .map(|(key, binding)| (key.clone(), binding.for_scope()))
            .collect();
        Self {
            bindings: Arc::new(RwLock::new(entries)),
            rules: Arc::new(RwLock::new(self.rules.read().await.clone())),
        }
    }

    async fn insert(&self, key: Key, binding: Binding) {
        let previous = self.bindings.write().await.insert(key.clone(), binding);
        let replaced = previous.is_some();
        // Services may run user-defined destructors.
        drop(previous);
        if replaced {
            self.notify_rebound(&key).await;
        }
    }

    /// Replace a named binding with a factory run on every resolution.
    pub async fn bind<F>(&self, key: impl Into<String>, factory: F)
    where
        F: Fn() -> BoxedService + Send + Sync + 'static,
    {
        self.insert(
            Key::Name(key.into()),
            Binding::Transient(Arc::new(move || Arc::new(factory()))),
        )
        .await;
    }

    /// Register one shared value for all scopes.
    pub async fn singleton<F>(&self, key: impl Into<String>, factory: F)
    where
        F: Fn() -> BoxedService + Send + Sync + 'static,
    {
        self.insert(
            Key::Name(key.into()),
            Binding::Singleton(Arc::new(factory())),
        )
        .await;
    }

    /// Run a named factory once in each request or job scope.
    pub async fn scoped<F>(&self, key: impl Into<String>, factory: F)
    where
        F: Fn() -> BoxedService + Send + Sync + 'static,
    {
        self.insert(
            Key::Name(key.into()),
            Binding::Scoped(Arc::new(move || Arc::new(factory())), Arc::default()),
        )
        .await;
    }

    pub async fn bind_type<T, F>(&self, factory: F)
    where
        T: Any + Send + Sync,
        F: Fn() -> T + Send + Sync + 'static,
    {
        self.insert(
            Key::Type(TypeId::of::<T>()),
            Binding::Transient(Arc::new(move || Arc::new(factory()))),
        )
        .await;
    }

    pub async fn singleton_type<T, F>(&self, factory: F)
    where
        T: Any + Send + Sync,
        F: Fn() -> T + Send + Sync + 'static,
    {
        self.insert(
            Key::Type(TypeId::of::<T>()),
            Binding::Singleton(Arc::new(factory())),
        )
        .await;
    }

    /// Resolve one shared instance per request or job scope.
    pub async fn scoped_type<T, F>(&self, factory: F)
    where
        T: Any + Send + Sync,
        F: Fn() -> T + Send + Sync + 'static,
    {
        self.insert(
            Key::Type(TypeId::of::<T>()),
            Binding::Scoped(Arc::new(move || Arc::new(factory())), Arc::default()),
        )
        .await;
    }

    async fn resolve(&self, key: Key) -> Result<Option<Service>> {
        loop {
            // Release the registry lock before calling provider or factory code.
            let binding = self.bindings.read().await.get(&key).cloned();
            let instance = match binding {
                None => return Ok(None),
                Some(Binding::Singleton(service)) => service,
                Some(Binding::Transient(factory)) => factory(),
                Some(Binding::Scoped(factory, cell) | Binding::Lazy(factory, cell)) => {
                    cell.get_or_init(|| factory()).clone()
                }
                Some(Binding::Deferred(provider)) => {
                    let services = provider.load().await?;
                    let mut entries = self.bindings.write().await;
                    for (provided, service) in services {
                        if matches!(entries.get(provided),Some(Binding::Deferred(active)) if Arc::ptr_eq(active,&provider))
                        {
                            entries.insert(provided.clone(), service.for_scope());
                        }
                    }
                    continue;
                }
            };
            self.notify_resolution(&key, &instance).await;
            return Ok(Some(instance));
        }
    }

    /// Resolve by name. Use [`Container::try_make`] for provider errors.
    pub async fn make(&self, key: &str) -> Option<Arc<BoxedService>> {
        self.try_make(key).await.ok().flatten()
    }

    pub async fn try_make(&self, key: &str) -> Result<Option<Arc<BoxedService>>> {
        Ok(self
            .resolve(Key::Name(key.to_owned()))
            .await?
            .and_then(|item| item.downcast().ok()))
    }

    /// Resolve by type. Use [`Container::try_make_type`] for provider errors.
    pub async fn make_type<T: Any + Send + Sync>(&self) -> Option<Arc<T>> {
        self.try_make_type().await.ok().flatten()
    }

    pub async fn try_make_type<T: Any + Send + Sync>(&self) -> Result<Option<Arc<T>>> {
        Ok(self
            .resolve(Key::Type(TypeId::of::<T>()))
            .await?
            .and_then(|item| item.downcast().ok()))
    }

    pub async fn has(&self, key: &str) -> bool {
        self.bindings
            .read()
            .await
            .contains_key(&Key::Name(key.to_owned()))
    }

    pub async fn has_type<T: Any + Send + Sync>(&self) -> bool {
        self.bindings
            .read()
            .await
            .contains_key(&Key::Type(TypeId::of::<T>()))
    }
}

struct Registration {
    provider: Arc<dyn ServiceProvider>,
    deferred: Option<Vec<Key>>,
}

/// Runs eager providers in two phases. Deferred providers register and boot on
/// first resolution, once per application. Their dependencies must be eager
/// services and they may publish only the keys declared at registration.
#[derive(Default)]
pub struct Application {
    container: Container,
    providers: Vec<Registration>,
    active: Vec<Arc<dyn ServiceProvider>>,
    booted: bool,
}

impl Application {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn provider<P: ServiceProvider + 'static>(mut self, provider: P) -> Self {
        let deferred = provider.is_deferred().then(|| {
            provider
                .provides()
                .into_iter()
                .map(|name| Key::Name(name.into()))
                .chain(provider.provides_types().into_iter().map(Key::Type))
                .collect()
        });
        self.providers.push(Registration {
            provider: Arc::new(provider),
            deferred,
        });
        self.booted = false;
        self
    }

    /// Register a provider implementing the dedicated deferred-provider trait.
    pub fn deferred_provider<P: DeferredProvider + 'static>(mut self, provider: P) -> Self {
        let keys = provider
            .deferred_provides()
            .into_iter()
            .map(|name| Key::Name(name.into()))
            .chain(provider.provides_types().into_iter().map(Key::Type))
            .collect();
        self.providers.push(Registration {
            provider: Arc::new(provider),
            deferred: Some(keys),
        });
        self.booted = false;
        self
    }

    pub fn container(&self) -> &Container {
        &self.container
    }

    pub async fn bind<F>(&mut self, key: impl Into<String>, factory: F)
    where
        F: Fn() -> BoxedService + Send + Sync + 'static,
    {
        self.container.bind(key, factory).await;
    }

    pub async fn singleton<F>(&mut self, key: impl Into<String>, factory: F)
    where
        F: Fn() -> BoxedService + Send + Sync + 'static,
    {
        self.container.singleton(key, factory).await;
    }

    pub async fn make(&self, key: &str) -> Option<Arc<BoxedService>> {
        self.container.make(key).await
    }

    /// Boot newly added providers once, after all eager registrations finish.
    pub async fn boot(mut self) -> Result<Self> {
        if self.booted {
            return Ok(self);
        }
        let registrations = std::mem::take(&mut self.providers);
        let mut eager = Vec::new();
        let mut pending = Vec::new();
        for item in registrations {
            if let Some(keys) = item.deferred {
                pending.push((item.provider, keys));
            } else {
                item.provider.register(&mut self).await?;
                eager.push(item.provider);
            }
        }

        if !pending.is_empty() {
            let dependencies = self.container.new_scope().await;
            dependencies
                .bindings
                .write()
                .await
                .retain(|_, entry| !matches!(entry, Binding::Deferred(_)));
            let mut entries = self.container.bindings.write().await;
            let mut keys = HashSet::new();
            for (_, group) in &pending {
                ensure!(
                    !group.is_empty(),
                    "A deferred provider must declare a service"
                );
                for key in group {
                    ensure!(
                        keys.insert(key.clone()) && !entries.contains_key(key),
                        "Duplicate deferred service registration"
                    );
                }
            }
            for (provider, keys) in pending {
                let deferred = Arc::new(Deferred {
                    provider,
                    keys,
                    eager: dependencies.clone(),
                    loaded: OnceCell::new(),
                });
                for key in &deferred.keys {
                    entries.insert(key.clone(), Binding::Deferred(deferred.clone()));
                }
                self.active.push(deferred.provider.clone());
            }
        }
        for provider in &eager {
            provider.boot(&self).await?;
        }
        self.active.extend(eager);
        self.booted = true;
        Ok(self)
    }

    pub fn is_booted(&self) -> bool {
        self.booted
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_container_bind() {
        let container = Container::new();
        container.bind("test", || Box::new(42i32)).await;

        let service = container.make("test").await.unwrap();
        let value = service.downcast_ref::<i32>().unwrap();
        assert_eq!(*value, 42);
    }

    #[tokio::test]
    async fn test_container_singleton() {
        let container = Container::new();
        container.singleton("counter", || Box::new(0i32)).await;

        let service1 = container.make("counter").await.unwrap();
        let service2 = container.make("counter").await.unwrap();

        // Should be the same instance
        assert!(Arc::ptr_eq(&service1, &service2));
    }

    #[tokio::test]
    async fn test_container_has() {
        let container = Container::new();
        assert!(!container.has("test").await);

        container.bind("test", || Box::new(42i32)).await;
        assert!(container.has("test").await);
    }

    #[tokio::test]
    async fn test_application_boot() {
        use async_trait::async_trait;

        struct TestProvider;

        #[async_trait]
        impl ServiceProvider for TestProvider {
            async fn register(&self, app: &mut Application) -> anyhow::Result<()> {
                app.bind("test", || Box::new(42i32)).await;
                Ok(())
            }
        }

        let app = Application::new()
            .provider(TestProvider)
            .boot()
            .await
            .unwrap();

        assert!(app.is_booted());
        assert!(app.container().has("test").await);
    }
}
