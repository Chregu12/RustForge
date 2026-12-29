//! Typed interface bindings, contextual injection, decoration and container events.
use super::{Binding, BoxedService, Container, Factory, Key, Service};
use anyhow::{anyhow, bail, Result};
use std::{
    any::{type_name, Any, TypeId},
    collections::{hash_map::Entry, HashMap},
    marker::PhantomData,
    sync::Arc,
};

type Resolution = Arc<dyn Fn(&Service) + Send + Sync>;
type Rebound = Arc<dyn Fn() + Send + Sync>;

#[derive(Default, Clone)]
pub(super) struct Rules {
    tags: HashMap<String, Vec<String>>,
    resolving: HashMap<Key, Vec<Resolution>>,
    rebound: HashMap<Key, Vec<Rebound>>,
}

/// When a factory is first called and how long the returned instance lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lifetime {
    /// Build each time the service is requested.
    Transient,
    /// Build on first use in each independent request or job.
    Scoped,
    /// Build on first use across the application and its child scopes.
    Singleton,
}

impl Lifetime {
    fn binding(self, factory: Factory) -> Binding {
        match self {
            Self::Transient => Binding::Transient(factory),
            Self::Scoped => Binding::Scoped(factory, Arc::default()),
            Self::Singleton => Binding::Lazy(factory, Arc::default()),
        }
    }
}

struct Context<C, T: ?Sized>(Arc<T>, PhantomData<fn(&C)>);

/// A type with a fallible constructor accepting dependencies from a container.
/// Use [`inject!`](crate::inject) for ordinary structs with `Arc` fields.
#[crate::async_trait]
pub trait Injectable: Sized + Send + Sync + 'static {
    async fn inject(services: &Container) -> Result<Self>;
}

/// Declare constructor injection for named fields. Each service is injected as
/// an `Arc<T>`. Interface bindings can differ for each consuming struct.
///
/// ```
/// use rf_providers::{inject, Container, Lifetime};
/// use std::sync::Arc;
/// trait Transport: Send + Sync { fn name(&self) -> &'static str; }
/// struct Local;
/// impl Transport for Local { fn name(&self) -> &'static str { "local" } }
/// struct Inbox { page: Arc<usize>, driver: Arc<dyn Transport> }
/// inject!(Inbox { page: usize } contracts { driver: dyn Transport });
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() -> rf_providers::Result<()> {
/// let app = Container::new();
/// app.instance(50usize).await;
/// app.bind_contract::<dyn Transport>(Lifetime::Scoped, || Arc::new(Local)).await;
/// let inbox = app.construct::<Inbox>().await?;
/// assert_eq!(inbox.driver.name(), "local");
/// assert_eq!(*inbox.page, 50);
/// # Ok(()) }
/// ```
#[macro_export]
macro_rules! inject {
    ($target:ty { $($field:ident : $service:ty),* $(,)? }
     $(contracts { $($name:ident : $interface:ty),* $(,)? })?) => {
        #[$crate::async_trait]
        impl $crate::Injectable for $target {
            async fn inject(container: &$crate::Container) -> $crate::Result<Self> {
                let _ = container;
                Ok(Self {
                    $($field: container.require::<$service>().await?,)*
                    $($($name: container.make_for::<Self, $interface>().await?,)*)?
                })
            }
        }
    };
}

impl Container {
    /// Install an already constructed object, keeping its identity across scopes.
    pub async fn instance<T: Any + Send + Sync>(&self, value: T) -> Arc<T> {
        let instance = Arc::new(value);
        self.insert(
            Key::Type(TypeId::of::<T>()),
            Binding::Singleton(instance.clone()),
        )
        .await;
        instance
    }

    /// Atomically supply a default. Losing factories are never called.
    pub async fn bind_if<T: Any + Send + Sync>(
        &self,
        lifetime: Lifetime,
        factory: impl Fn() -> T + Send + Sync + 'static,
    ) -> bool {
        let binding = lifetime.binding(Arc::new(move || Arc::new(factory())));
        let mut entries = self.bindings.write().await;
        if let Entry::Vacant(slot) = entries.entry(Key::Type(TypeId::of::<T>())) {
            slot.insert(binding);
            true
        } else {
            false
        }
    }

    /// Register a Rust trait object. Its provider can declare `TypeId::of::<Arc<dyn Trait>>()`.
    pub async fn bind_contract<T: ?Sized + Send + Sync + 'static>(
        &self,
        lifetime: Lifetime,
        factory: impl Fn() -> Arc<T> + Send + Sync + 'static,
    ) {
        self.insert(
            Key::Type(TypeId::of::<Arc<T>>()),
            lifetime.binding(Arc::new(move || Arc::new(factory()))),
        )
        .await;
    }

    /// Select a different implementation only when resolving on behalf of `C`.
    pub async fn bind_for<C: 'static, T: ?Sized + Send + Sync + 'static>(
        &self,
        lifetime: Lifetime,
        factory: impl Fn() -> Arc<T> + Send + Sync + 'static,
    ) {
        self.insert(
            Key::Type(TypeId::of::<Context<C, T>>()),
            lifetime.binding(Arc::new(move || {
                Arc::new(Context::<C, T>(factory(), PhantomData))
            })),
        )
        .await;
    }

    /// Resolve a contextual contract with a fallback to the default implementation.
    pub async fn make_for<C: 'static, T: ?Sized + Send + Sync + 'static>(&self) -> Result<Arc<T>> {
        if let Some(instance) = self.try_make_type::<Context<C, T>>().await? {
            Ok(instance.0.clone())
        } else {
            self.contract::<T>().await
        }
    }

    /// Resolve an interface registered via [`Container::bind_contract`].
    pub async fn contract<T: ?Sized + Send + Sync + 'static>(&self) -> Result<Arc<T>> {
        Ok((*self.require::<Arc<T>>().await?).clone())
    }

    /// Preserve provider errors and report the missing concrete type.
    pub async fn require<T: Any + Send + Sync>(&self) -> Result<Arc<T>> {
        self.try_make_type()
            .await?
            .ok_or_else(|| anyhow!("Unbound service {}", type_name::<T>()))
    }

    /// Prefer an explicit binding, otherwise invoke the declared constructor.
    pub async fn construct<T: Injectable>(&self) -> Result<Arc<T>> {
        match self.try_make_type().await? {
            Some(instance) => Ok(instance),
            None => Ok(Arc::new(T::inject(self).await?)),
        }
    }

    /// Invoke a callback using a resolved or automatically constructed dependency.
    pub async fn call<T: Injectable, R>(&self, call: impl FnOnce(Arc<T>) -> R) -> Result<R> {
        Ok(call(self.construct::<T>().await?))
    }

    /// Group named services in registration order. Repeated names resolve once.
    pub async fn tag<I, N>(&self, tag: impl Into<String>, services: I)
    where
        I: IntoIterator<Item = N>,
        N: Into<String>,
    {
        let names: Vec<String> = services.into_iter().map(Into::into).collect();
        let tag = tag.into();
        let mut rules = self.rules.write().await;
        let group = rules.tags.entry(tag).or_default();
        for name in names {
            if !group.contains(&name) {
                group.push(name);
            }
        }
    }

    /// Fail if a tagged provider is broken or missing instead of returning a partial collection.
    pub async fn tagged(&self, tag: &str) -> Result<Vec<Arc<BoxedService>>> {
        let names = self
            .rules
            .read()
            .await
            .tags
            .get(tag)
            .cloned()
            .unwrap_or_default();
        let mut result = Vec::with_capacity(names.len());
        for name in names {
            result.push(
                self.try_make(&name)
                    .await?
                    .ok_or_else(|| anyhow!("Unbound tagged service {name}"))?,
            );
        }
        Ok(result)
    }

    /// Add a decorator, preserving transient, scoped or singleton lifetimes.
    /// A changed scoped definition starts a fresh instance in this scope.
    pub async fn extend<T: Any + Send + Sync>(
        &self,
        decorate: impl Fn(Arc<T>) -> T + Send + Sync + 'static,
    ) -> Result<()> {
        let key = Key::Type(TypeId::of::<T>());
        if matches!(
            self.bindings.read().await.get(&key),
            Some(Binding::Deferred(_))
        ) {
            self.require::<T>().await?;
        }
        let mut entries = self.bindings.write().await;
        let Some(original) = entries.get(&key).cloned() else {
            bail!("Cannot extend unbound service {}", type_name::<T>());
        };
        let (lifetime, factory): (_, Factory) = match original {
            Binding::Transient(factory) => (Lifetime::Transient, factory),
            Binding::Scoped(factory, _) => (Lifetime::Scoped, factory),
            Binding::Singleton(value) => (Lifetime::Singleton, Arc::new(move || value.clone())),
            Binding::Lazy(factory, shared) => (
                Lifetime::Singleton,
                Arc::new(move || shared.get_or_init(|| factory()).clone()),
            ),
            Binding::Deferred(_) => bail!("Service registration changed during extension"),
        };
        let replacement = lifetime.binding(Arc::new(move || {
            let value = factory()
                .downcast::<T>()
                .expect("typed binding must retain its type");
            Arc::new(decorate(value))
        }));
        let previous = entries.insert(key.clone(), replacement);
        drop(entries);
        drop(previous);
        self.notify_rebound(&key).await;
        Ok(())
    }

    /// Observe successful lookups, including repeated lookups of a singleton.
    pub async fn resolving<T: Any + Send + Sync>(
        &self,
        listener: impl Fn(Arc<T>) + Send + Sync + 'static,
    ) {
        let listener: Resolution = Arc::new(move |value| {
            if let Ok(service) = value.clone().downcast::<T>() {
                listener(service);
            }
        });
        self.rules
            .write()
            .await
            .resolving
            .entry(Key::Type(TypeId::of::<T>()))
            .or_default()
            .push(listener);
    }

    /// Observe replacement of a definition without eagerly resolving its factory.
    pub async fn rebinding<T: Any + Send + Sync>(
        &self,
        listener: impl Fn() + Send + Sync + 'static,
    ) {
        self.rules
            .write()
            .await
            .rebound
            .entry(Key::Type(TypeId::of::<T>()))
            .or_default()
            .push(Arc::new(listener));
    }

    pub(super) async fn notify_resolution(&self, key: &Key, value: &Service) {
        let observers = self.rules.read().await.resolving.get(key).cloned();
        if let Some(observers) = observers {
            for observer in observers {
                observer(value);
            }
        }
    }

    pub(super) async fn notify_rebound(&self, key: &Key) {
        let observers = self.rules.read().await.rebound.get(key).cloned();
        if let Some(observers) = observers {
            for observer in observers {
                observer();
            }
        }
    }
}
