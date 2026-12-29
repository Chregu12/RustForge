//! Global router registry for managing routes across the application.
//!
//! This module provides a thread-safe global router that can be accessed
//! from anywhere in the application.

use crate::{NamedRoute, Route as RfRoute, RouteRegistry};
use axum::handler::Handler;
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response as AxumResponse};
use axum::routing::MethodRouter;
use axum::Router;
use once_cell::sync::Lazy;
use parking_lot::RwLock;
use std::collections::HashMap;
use std::sync::Arc;

// Each registration owns its stack. Re-registering the same path and method
// must not let a previous builder change the replacement handler.
type LayerFn = Box<dyn Fn(MethodRouter) -> MethodRouter + Send + Sync>;
pub(super) type RouteLayers = Arc<RwLock<Vec<LayerFn>>>;

#[derive(Clone)]
pub(super) struct HandlerEntry {
    router: MethodRouter,
    layers: RouteLayers,
}

impl HandlerEntry {
    pub(super) fn build(&self) -> MethodRouter {
        // The first declared middleware is outermost, so it runs first.
        self.layers
            .read()
            .iter()
            .rev()
            .fold(self.router.clone(), |router, layer| layer(router))
    }
}

/// Information about a registered route
#[derive(Debug, Clone)]
pub struct RouteInfo {
    /// The route definition
    pub route: RfRoute,
    /// Whether this route has been registered with Axum
    pub registered: bool,
}

/// Global router registry that maintains all routes in the application.
pub struct GlobalRouter {
    /// All registered routes (metadata: methods, uri, name, middleware).
    pub(super) routes: RwLock<Vec<RouteInfo>>,
    pub(super) bindings: RwLock<super::dispatch::Bindings>,
    /// Named route registry
    named_routes: RwLock<RouteRegistry>,
    /// Route groups
    groups: RwLock<Vec<String>>,
    /// Middleware registry
    middleware: RwLock<HashMap<String, Vec<String>>>,
    /// Real, executable Axum handlers keyed by path, then by HTTP method. Each
    /// per-method entry is a single-method [`MethodRouter`]; keying by method lets a
    /// later registration of the *same* method+path **overwrite** the previous one
    /// idempotently instead of panicking with axum's "Overlapping method route".
    /// [`build_router`](Self::build_router) merges each path's per-method routers
    /// (which are, by construction, non-overlapping) into a router that actually
    /// serves traffic.
    pub(super) handlers: RwLock<HashMap<String, HashMap<Method, HandlerEntry>>>,
}

impl std::fmt::Debug for GlobalRouter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GlobalRouter")
            .field("routes", &self.routes.read().len())
            .field("handler_paths", &self.handlers.read().len())
            .finish()
    }
}

impl GlobalRouter {
    /// Create a new global router.
    pub fn new() -> Self {
        Self {
            routes: RwLock::new(Vec::new()),
            bindings: RwLock::default(),
            named_routes: RwLock::new(RouteRegistry::new()),
            groups: RwLock::new(Vec::new()),
            middleware: RwLock::new(HashMap::new()),
            handlers: RwLock::new(HashMap::new()),
        }
    }

    /// Register a real Axum handler for `path`+`method` as a single-method
    /// [`MethodRouter`].
    ///
    /// Registering the same `method`+`path` twice **overwrites** the previous
    /// handler (last registration wins) instead of panicking with axum's
    /// "Overlapping method route" — route collisions are recoverable, not fatal.
    /// Distinct methods on the same path are kept side by side and merged in
    /// [`build_router`](Self::build_router). `global_router().clear()` is the
    /// supported way to reset the registry before rebuilding.
    pub(super) fn upsert_handler(
        &self,
        path: String,
        method: Method,
        router: MethodRouter,
        layers: RouteLayers,
    ) {
        let mut handlers = self.handlers.write();
        let previous = handlers
            .entry(path)
            .or_default()
            .insert(method, HandlerEntry { router, layers });
        drop(handlers);
        drop(previous);
    }

    /// Register a `GET` handler that will actually serve `path`.
    pub fn add_get<H, T>(&self, path: impl Into<String>, handler: H)
    where
        H: Handler<T, ()>,
        T: 'static,
    {
        self.upsert_handler(
            path.into(),
            Method::GET,
            axum::routing::get(handler),
            RouteLayers::default(),
        );
    }

    /// Register a `POST` handler that will actually serve `path`.
    pub fn add_post<H, T>(&self, path: impl Into<String>, handler: H)
    where
        H: Handler<T, ()>,
        T: 'static,
    {
        self.upsert_handler(
            path.into(),
            Method::POST,
            axum::routing::post(handler),
            RouteLayers::default(),
        );
    }

    /// Register a `PUT` handler that will actually serve `path`.
    pub fn add_put<H, T>(&self, path: impl Into<String>, handler: H)
    where
        H: Handler<T, ()>,
        T: 'static,
    {
        self.upsert_handler(
            path.into(),
            Method::PUT,
            axum::routing::put(handler),
            RouteLayers::default(),
        );
    }

    /// Register a `PATCH` handler that will actually serve `path`.
    pub fn add_patch<H, T>(&self, path: impl Into<String>, handler: H)
    where
        H: Handler<T, ()>,
        T: 'static,
    {
        self.upsert_handler(
            path.into(),
            Method::PATCH,
            axum::routing::patch(handler),
            RouteLayers::default(),
        );
    }

    /// Register a `DELETE` handler that will actually serve `path`.
    pub fn add_delete<H, T>(&self, path: impl Into<String>, handler: H)
    where
        H: Handler<T, ()>,
        T: 'static,
    {
        self.upsert_handler(
            path.into(),
            Method::DELETE,
            axum::routing::delete(handler),
            RouteLayers::default(),
        );
    }

    /// Register a new route.
    pub fn register_route(&self, route: RfRoute) {
        self.index_route(route, false);
    }

    pub(super) fn index_route(&self, route: RfRoute, registered: bool) {
        let mut routes = self.routes.write();

        let mut index = self.named_routes.write();
        if let Some(name) = &route.name {
            let named_route = NamedRoute::new(name, &route.uri);
            index.register(named_route);
        }
        if let Some(handler) = route.metadata("handler") {
            index.register_action(handler, &route.uri);
        }

        routes.push(RouteInfo { route, registered });
    }

    /// Get all registered routes.
    pub fn routes(&self) -> Vec<RfRoute> {
        self.routes
            .read()
            .iter()
            .map(|info| info.route.clone())
            .collect()
    }

    /// Get a route by name.
    pub fn get_route(&self, name: &str) -> Option<RfRoute> {
        self.routes
            .read()
            .iter()
            .find(|info| info.route.name.as_deref() == Some(name))
            .map(|info| info.route.clone())
    }

    /// Generate a URL for a named route.
    pub fn url(&self, name: &str, params: &HashMap<String, String>) -> Option<String> {
        let params_converted: HashMap<String, crate::ParamValue> = params
            .iter()
            .map(|(k, v)| (k.clone(), crate::ParamValue::String(v.clone())))
            .collect();

        self.named_routes
            .read()
            .get(name)?
            .resolve(&params_converted, &HashMap::new())
    }

    /// Snapshot this registry's named routes for public URL generation.
    pub fn named_route_snapshot(&self) -> RouteRegistry {
        self.named_routes.read().clone()
    }

    /// Resolve the route associated with an action, including unnamed routes.
    pub fn action(&self, handler: &str, params: &HashMap<String, String>) -> Option<String> {
        self.named_routes.read().action(handler, params)
    }

    /// Configure signed and absolute route generation against the current registrations.
    pub fn url_generator(
        &self,
        origin: impl Into<String>,
        signing_key: impl Into<String>,
    ) -> crate::UrlGenerator {
        crate::UrlGenerator::from_registry(origin, signing_key, self.named_routes.read().clone())
    }

    /// Register a route group.
    pub fn register_group(&self, group: String) {
        let mut groups = self.groups.write();
        if !groups.contains(&group) {
            groups.push(group);
        }
    }

    /// List the path prefixes declared by groups.
    pub fn registered_groups(&self) -> Vec<String> {
        self.groups.read().clone()
    }

    /// Register middleware for a group.
    pub fn register_middleware(&self, group: String, middleware: Vec<String>) {
        self.middleware.write().insert(group, middleware);
    }

    /// Get middleware for a group.
    pub fn get_middleware(&self, group: &str) -> Vec<String> {
        self.middleware
            .read()
            .get(group)
            .cloned()
            .unwrap_or_default()
    }

    /// Clear all routes (useful for testing).
    pub fn clear(&self) {
        // Use the same lock order as try_build_router and drop user callbacks
        // outside the locks. A callback may own another registry guard.
        let old = {
            let mut routes = self.routes.write();
            let mut bindings = self.bindings.write();
            let mut handlers = self.handlers.write();
            routes.clear();
            *self.named_routes.write() = RouteRegistry::new();
            self.groups.write().clear();
            self.middleware.write().clear();
            (
                std::mem::take(&mut *bindings),
                std::mem::take(&mut *handlers),
            )
        };
        drop(old);
    }

    /// Build an Axum [`Router`] that actually serves every registered handler.
    ///
    /// Each path's accumulated method router (from `add_get`/`add_post`/…) is
    /// mounted, producing a router ready to hand to `axum::serve`.
    /// Each path's method router is wrapped with a `route_layer` that captures the
    /// matched path parameters (e.g. `id` in `/posts/{id}`) into the implicit-request
    /// context. Because that layer runs *after* axum's route matching, `RawPathParams`
    /// is populated by then — unlike the outer `capture_request` layer, which runs
    /// before matching and only sees query/body/multipart. A handler with no
    /// arguments can therefore read `input::<i64>("id")` for `/posts/{id}`.
    ///
    /// # Framework default 404 / 405 responses
    ///
    /// The built router carries two framework **default** fallbacks so that
    /// unmatched traffic is answered with the same JSON `{"error","message"}`
    /// envelope the framework uses everywhere else, instead of raw axum's
    /// empty-body / no-content-type defaults:
    ///
    /// * an **unmatched path** yields a JSON `404` (`not_found_fallback`);
    /// * a **wrong HTTP method** on a known path yields a JSON `405`
    ///   (`method_not_allowed_fallback`).
    ///
    /// Both are *defaults*: an application can still call `.fallback(...)` on the
    /// returned [`Router`] to install its own 404 handler (it replaces the
    /// default), so apps that already register a fallback are unaffected.
    ///
    /// Panics if the route declarations cannot be resolved. Call
    /// [`Self::try_build_router`] for a recoverable startup error.
    pub fn build_router(&self) -> Router {
        self.try_build_router()
            .unwrap_or_else(|error| panic!("Invalid route registry: {error}"))
    }
}

/// Framework default fallback for unmatched paths: a JSON `404` carrying the
/// framework's `{"error","message"}` error envelope with
/// `content-type: application/json`.
pub(super) async fn not_found_fallback() -> AxumResponse {
    (
        StatusCode::NOT_FOUND,
        axum::Json(serde_json::json!({
            "error": "not_found",
            "message": "The requested resource was not found.",
        })),
    )
        .into_response()
}

/// Framework default fallback for a wrong HTTP method on a matched path: a JSON
/// `405` carrying the framework's `{"error","message"}` error envelope with
/// `content-type: application/json`.
pub(super) async fn method_not_allowed_fallback() -> AxumResponse {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        axum::Json(serde_json::json!({
            "error": "method_not_allowed",
            "message": "The HTTP method is not allowed for this resource.",
        })),
    )
        .into_response()
}

impl Default for GlobalRouter {
    fn default() -> Self {
        Self::new()
    }
}

/// Global router instance accessible from anywhere in the application.
pub static GLOBAL_ROUTER: Lazy<GlobalRouter> = Lazy::new(GlobalRouter::new);

/// Get a reference to the global router.
///
/// # Examples
///
/// ```rust
/// use rf_routing::global_router;
///
/// let router = global_router();
/// let routes = router.routes();
/// ```
pub fn global_router() -> &'static GlobalRouter {
    &GLOBAL_ROUTER
}

/// Register a real `GET` route with a handler that actually serves traffic.
///
/// Build the served router with `global_router().build_router()`.
///
/// ```rust,no_run
/// use rf_routing::{get, global_router};
///
/// async fn home() -> &'static str { "hello" }
///
/// # fn main() {
/// get("/", home);
/// let app = global_router().build_router();
/// # let _ = app;
/// # }
/// ```
pub fn get<H, T>(path: impl Into<String>, handler: H)
where
    H: Handler<T, ()>,
    T: 'static,
{
    global_router().add_get(path, handler);
}

/// Register a real `POST` route handler on the global router.
pub fn post<H, T>(path: impl Into<String>, handler: H)
where
    H: Handler<T, ()>,
    T: 'static,
{
    global_router().add_post(path, handler);
}

/// Register a real `PUT` route handler on the global router.
pub fn put<H, T>(path: impl Into<String>, handler: H)
where
    H: Handler<T, ()>,
    T: 'static,
{
    global_router().add_put(path, handler);
}

/// Register a real `PATCH` route handler on the global router.
pub fn patch<H, T>(path: impl Into<String>, handler: H)
where
    H: Handler<T, ()>,
    T: 'static,
{
    global_router().add_patch(path, handler);
}

/// Register a real `DELETE` route handler on the global router.
pub fn delete<H, T>(path: impl Into<String>, handler: H)
where
    H: Handler<T, ()>,
    T: 'static,
{
    global_router().add_delete(path, handler);
}

/// Unit tests that mutate the process-global router must own it through the last assertion.
#[cfg(test)]
pub(super) fn test_registry() -> parking_lot::MutexGuard<'static, ()> {
    static TESTS: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
    let guard = TESTS.lock();
    global_router().clear();
    guard
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HttpMethod;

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

        let groups = router.groups.read();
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
        assert_eq!(router.groups.read().len(), 0);
    }

    #[test]
    fn test_overlapping_method_route_does_not_panic() {
        // A4 regression: registering the same method+path twice must NOT panic
        // (previously axum's "Overlapping method route" aborted the process), and
        // building the router afterwards must also succeed.
        async fn v1() -> &'static str {
            "v1"
        }
        async fn v2() -> &'static str {
            "v2"
        }

        let router = GlobalRouter::new();
        router.add_get("/dup", v1);
        router.add_get("/dup", v2); // same method+path -> overwrite, no panic
        router.add_post("/dup", v1); // distinct method on same path -> coexists

        // Only one path entry, holding two distinct methods.
        assert_eq!(router.handlers.read().len(), 1);
        assert_eq!(router.handlers.read()["/dup"].len(), 2);

        // Building the served router must not panic.
        let _app = router.build_router();
    }

    #[tokio::test]
    async fn test_default_json_404_and_405_fallbacks() {
        use axum::body::{to_bytes, Body};
        use axum::http::Request;
        use tower::ServiceExt;

        async fn home() -> &'static str {
            "home"
        }

        let router = GlobalRouter::new();
        router.add_get("/", home);
        let app = router.build_router();

        // Unmatched path -> JSON 404 envelope.
        let resp = app
            .clone()
            .oneshot(Request::builder().uri("/nope").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            resp.headers().get("content-type").unwrap(),
            "application/json"
        );
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"], "not_found");
        assert!(body["message"].is_string());

        // Wrong method on a known path -> JSON 405 envelope.
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(
            resp.headers().get("content-type").unwrap(),
            "application/json"
        );
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"], "method_not_allowed");
        assert!(body["message"].is_string());
    }

    #[test]
    fn test_global_router_singleton() {
        let router1 = global_router();
        let router2 = global_router();

        // Both should point to the same instance
        assert!(std::ptr::eq(router1, router2));
    }
}
