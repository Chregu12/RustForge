//! Application services resolved inside a request or explicit job scope.
use axum::{
    extract::{FromRequestParts, Request, State},
    http::{request::Parts, StatusCode},
    middleware::Next,
    response::Response,
};
use rf_providers::{Application as Providers, BoxedService, Container, Error, Injectable, Result};
use std::{any::Any, future::Future, ops::Deref, sync::Arc};

tokio::task_local! {
    static ACTIVE: Container;
}

/// Access the service container attached to the current request or job.
/// A spawned task needs its own explicit [`App::scope`].
pub struct App;

impl App {
    /// Start an independent job or test scope with fresh scoped services.
    pub async fn scope<F: Future>(root: &Container, future: F) -> F::Output {
        ACTIVE.scope(root.new_scope().await, future).await
    }

    /// Get the current scope. No process-global fallback is installed.
    pub fn current() -> Option<Container> {
        ACTIVE.try_with(Clone::clone).ok()
    }

    fn active() -> Result<Container> {
        Self::current().ok_or_else(|| Error::msg("No active application service scope"))
    }

    /// Resolve a registered type or return its initialization error.
    pub async fn make<T: Any + Send + Sync>() -> Result<Arc<T>> {
        Self::active()?.require().await
    }

    /// Build a service with the dependencies of the current request.
    pub async fn construct<T: Injectable>() -> Result<Arc<T>> {
        Self::active()?.construct().await
    }

    /// Resolve a registered interface, including unsized Rust trait objects.
    pub async fn contract<T: ?Sized + Send + Sync + 'static>() -> Result<Arc<T>> {
        Self::active()?.contract().await
    }

    /// Resolve the driver selected for a specific consumer.
    pub async fn make_for<C: 'static, T: ?Sized + Send + Sync + 'static>() -> Result<Arc<T>> {
        Self::active()?.make_for::<C, T>().await
    }

    /// Resolve a group of named services in registration order.
    pub async fn tagged(tag: &str) -> Result<Vec<Arc<BoxedService>>> {
        Self::active()?.tagged(tag).await
    }

    /// Resolve a string-keyed service.
    pub async fn named(name: &str) -> Result<Arc<BoxedService>> {
        Self::active()?
            .try_make(name)
            .await?
            .ok_or_else(|| Error::msg("Unbound named service"))
    }
}

/// Axum extractor for a registered application service. Failed resolution
/// returns an opaque 500 and prevents the handler from running.
pub struct Service<T>(pub Arc<T>);

impl<T> Deref for Service<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl<S, T> FromRequestParts<S> for Service<T>
where
    S: Send + Sync,
    T: Any + Send + Sync,
{
    type Rejection = StatusCode;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Self::Rejection> {
        let container = parts
            .extensions
            .get::<Container>()
            .cloned()
            .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
        container
            .try_make_type()
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .map(Service)
            .ok_or(StatusCode::INTERNAL_SERVER_ERROR)
    }
}

pub(crate) async fn middleware(
    State(providers): State<Arc<Providers>>,
    mut request: Request,
    next: Next,
) -> Response {
    let scope = providers.container().new_scope().await;
    request.extensions_mut().insert(scope.clone());
    ACTIVE.scope(scope, next.run(request)).await
}
