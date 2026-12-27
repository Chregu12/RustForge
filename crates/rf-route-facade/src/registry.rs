//! Compatibility API for the controller registry. All public facade entry
//! points share the same process-global routes, bindings and named URLs.

use axum::Router;
use once_cell::sync::Lazy;
pub use rf_routing::facade::registry::RouteInfo;
use std::ops::Deref;

#[derive(Debug)]
enum Registry {
    Shared(&'static rf_routing::GlobalRouter),
    Owned(Box<rf_routing::GlobalRouter>),
}

/// A controller registry, retaining the generic router of the original facade.
#[derive(Debug)]
pub struct GlobalRouter(Registry);

impl Deref for GlobalRouter {
    type Target = rf_routing::GlobalRouter;

    fn deref(&self) -> &Self::Target {
        match &self.0 {
            Registry::Shared(routes) => routes,
            Registry::Owned(routes) => routes,
        }
    }
}

impl Default for GlobalRouter {
    fn default() -> Self {
        Self::new()
    }
}

impl GlobalRouter {
    /// A separate registry, useful for independently mounted applications.
    pub fn new() -> Self {
        Self(Registry::Owned(Box::default()))
    }

    /// Build a validated snapshot suitable for mounting on a router with state.
    pub fn try_build_router<S: Clone + Send + Sync + 'static>(
        &self,
    ) -> Result<Router<S>, crate::RouteBuildError> {
        self.deref()
            .try_build_router()
            .map(|router| router.with_state(()))
    }

    /// Panics on invalid definitions. Use [`Self::try_build_router`] to handle errors.
    pub fn build_router<S: Clone + Send + Sync + 'static>(&self) -> Router<S> {
        self.deref().build_router().with_state(())
    }
}

pub static GLOBAL_ROUTER: Lazy<GlobalRouter> =
    Lazy::new(|| GlobalRouter(Registry::Shared(rf_routing::global_router())));

/// Get the shared controller registry.
pub fn global_router() -> &'static GlobalRouter {
    &GLOBAL_ROUTER
}

/// Unit tests that mutate the process-global router must own it through the last assertion.
#[cfg(test)]
pub(crate) fn test_registry() -> parking_lot::MutexGuard<'static, ()> {
    static TESTS: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
    let guard = TESTS.lock();
    global_router().clear();
    guard
}

#[cfg(test)]
mod tests {
    use super::*;
    use rf_routing::{HttpMethod, Route as RfRoute};
    use std::collections::HashMap;

    #[test]
    fn test_global_router_register() {
        let router = GlobalRouter::new();

        let route = RfRoute::new("/test", vec![HttpMethod::Get]).name("test.route");

        router.register_route(route.clone());

        let routes = router.routes();
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].uri, "/test");
    }

    #[test]
    fn test_global_router_get_route() {
        let router = GlobalRouter::new();

        let route = RfRoute::new("/users", vec![HttpMethod::Get]).name("users.index");

        router.register_route(route);

        let found = router.get_route("users.index");
        assert!(found.is_some());
        assert_eq!(found.unwrap().uri, "/users");
    }

    #[test]
    fn test_global_router_url_generation() {
        let router = GlobalRouter::new();

        let route = RfRoute::new("/users/{id}", vec![HttpMethod::Get]).name("users.show");

        router.register_route(route);

        let mut params = HashMap::new();
        params.insert("id".to_string(), "123".to_string());

        let url = router.url("users.show", &params);
        assert_eq!(url, Some("/users/123".to_string()));
    }

    #[test]
    fn test_global_router_groups() {
        let router = GlobalRouter::new();

        router.register_group("api".to_string());
        router.register_group("admin".to_string());

        let groups = router.registered_groups();
        assert_eq!(groups.len(), 2);
        assert!(groups.contains(&"api".to_string()));
        assert!(groups.contains(&"admin".to_string()));
    }

    #[test]
    fn test_global_router_middleware() {
        let router = GlobalRouter::new();

        router.register_middleware(
            "api".to_string(),
            vec!["auth".to_string(), "throttle".to_string()],
        );

        let middleware = router.get_middleware("api");
        assert_eq!(middleware.len(), 2);
        assert_eq!(middleware[0], "auth");
        assert_eq!(middleware[1], "throttle");
    }

    #[test]
    fn test_global_router_clear() {
        let router = GlobalRouter::new();

        let route = RfRoute::new("/test", vec![HttpMethod::Get]);
        router.register_route(route);
        router.register_group("api".to_string());

        router.clear();

        assert_eq!(router.routes().len(), 0);
        assert_eq!(router.registered_groups().len(), 0);
    }

    #[test]
    fn test_global_router_singleton() {
        let router1 = global_router();
        let router2 = global_router();

        // Both should point to the same instance
        assert!(std::ptr::eq(router1, router2));
    }
}
