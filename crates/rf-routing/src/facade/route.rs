//! Route facade providing Laravel-style static routing API.
//!
//! This module provides the main `Route` struct with static-like methods
//! for defining routes in a Laravel-style syntax.

use crate::facade::builder::FacadeRouteBuilder;
use crate::facade::group::GroupBuilder;
use crate::facade::registry::{global_router, RouteLayers};
use crate::HttpMethod;
use axum::handler::Handler;
use axum::http::Method;
use axum::routing::{on, MethodFilter};

/// An executable route. Finish registering routes before building the router.
pub struct RegisteredRoute {
    path: String,
    methods: Vec<HttpMethod>,
    layers: RouteLayers,
}

impl RegisteredRoute {
    /// Register a URL name for this handler.
    pub fn name(self, name: impl Into<String>) -> Self {
        global_router().index_route(
            crate::Route::new(self.path.clone(), self.methods.clone()).name(name),
            true,
        );
        self
    }

    /// Run a real Axum middleware function for this handler only.
    /// Middleware runs in declaration order. A string label is not a guard.
    ///
    /// ```compile_fail
    /// use rf_routing::RouteFacade as Route;
    /// Route::get("/private", || async { "private" }).middleware("auth");
    /// ```
    pub fn middleware<F, Fut, R>(self, guard: F) -> Self
    where
        F: FnMut(axum::extract::Request, axum::middleware::Next) -> Fut
            + Clone
            + Send
            + Sync
            + 'static,
        Fut: std::future::Future<Output = R> + Send + 'static,
        R: axum::response::IntoResponse + 'static,
    {
        self.layers.write().push(Box::new(move |router| {
            router.route_layer(axum::middleware::from_fn(guard.clone()))
        }));
        self
    }
}

// Separate marker types let Rust infer the appropriate overload from the
// argument. A text label still returns the original metadata builder.
#[doc(hidden)]
pub struct Metadata;
#[doc(hidden)]
pub struct Callable<T>(std::marker::PhantomData<T>);

#[doc(hidden)]
pub trait RouteAction<Kind> {
    type Output;
    fn register_action(self, path: String, methods: Vec<HttpMethod>) -> Self::Output;
}

impl<S: Into<String>> RouteAction<Metadata> for S {
    type Output = FacadeRouteBuilder;

    fn register_action(self, path: String, methods: Vec<HttpMethod>) -> Self::Output {
        FacadeRouteBuilder::new(path, methods).metadata("handler", self)
    }
}

// Axum also implements Handler for static IntoResponse values, including
// strings. Match function signatures explicitly to preserve string routes.
macro_rules! callable_action {
    ($($arg:ident),*) => {
        impl<H, Fut, T: 'static, $($arg,)*> RouteAction<Callable<(T, ($($arg,)*))>> for H
        where
            H: Fn($($arg),*) -> Fut + Handler<T, ()>,
        {
            type Output = RegisteredRoute;
            fn register_action(self, path: String, methods: Vec<HttpMethod>) -> Self::Output {
                register_handler(path, methods, self)
            }
        }
        callable_action!(@rest $($arg),*);
    };
    (@rest $first:ident $(, $rest:ident)*) => { callable_action!($($rest),*); };
    (@rest) => {};
}
callable_action!(A1, A2, A3, A4, A5, A6, A7, A8, A9, A10, A11, A12, A13, A14, A15, A16);

fn register_handler<T: 'static>(
    path: String,
    methods: Vec<HttpMethod>,
    handler: impl Handler<T, ()>,
) -> RegisteredRoute {
    let layers = RouteLayers::default();
    for method in &methods {
        let (verb, filter) = match method {
            HttpMethod::Get => (Method::GET, MethodFilter::GET),
            HttpMethod::Post => (Method::POST, MethodFilter::POST),
            HttpMethod::Put => (Method::PUT, MethodFilter::PUT),
            HttpMethod::Patch => (Method::PATCH, MethodFilter::PATCH),
            HttpMethod::Delete => (Method::DELETE, MethodFilter::DELETE),
            HttpMethod::Options => (Method::OPTIONS, MethodFilter::OPTIONS),
            HttpMethod::Head => (Method::HEAD, MethodFilter::HEAD),
        };
        global_router().upsert_handler(
            path.clone(),
            verb,
            on(filter, handler.clone()),
            layers.clone(),
        );
    }
    RegisteredRoute {
        path,
        methods,
        layers,
    }
}

/// The Route facade providing a static-like API for defining routes.
///
/// Pass a Rust handler to serve a request. Passing a string retains the
/// legacy route metadata API and does not register an HTTP handler.
///
/// ```rust,no_run
/// use rf_routing::RouteFacade as Route;
///
/// async fn index() -> &'static str { "List of posts" }
/// Route::get("/posts", index).name("posts.index");
/// Route::post("/posts", || async { "Created" });
/// ```
pub struct Route;

impl Route {
    /// Access the controller bindings and validated router for this facade.
    pub fn registry() -> &'static crate::GlobalRouter {
        crate::global_router()
    }

    /// Resolve all declarations into a ready-to-serve Axum router.
    pub fn router() -> Result<axum::Router, crate::RouteBuildError> {
        Self::registry().try_build_router()
    }

    /// Register a `GET` handler or build metadata for a string label.
    pub fn get<H: RouteAction<K>, K>(path: impl Into<String>, handler: H) -> H::Output {
        handler.register_action(path.into(), vec![HttpMethod::Get])
    }

    /// Register a `POST` handler or build metadata for a string label.
    pub fn post<H: RouteAction<K>, K>(path: impl Into<String>, handler: H) -> H::Output {
        handler.register_action(path.into(), vec![HttpMethod::Post])
    }

    /// Register a `PUT` handler or build metadata for a string label.
    pub fn put<H: RouteAction<K>, K>(path: impl Into<String>, handler: H) -> H::Output {
        handler.register_action(path.into(), vec![HttpMethod::Put])
    }

    /// Register a `PATCH` handler or build metadata for a string label.
    pub fn patch<H: RouteAction<K>, K>(path: impl Into<String>, handler: H) -> H::Output {
        handler.register_action(path.into(), vec![HttpMethod::Patch])
    }

    /// Register a `DELETE` handler or build metadata for a string label.
    pub fn delete<H: RouteAction<K>, K>(path: impl Into<String>, handler: H) -> H::Output {
        handler.register_action(path.into(), vec![HttpMethod::Delete])
    }

    /// Register an `OPTIONS` handler or build metadata for a string label.
    pub fn options<H: RouteAction<K>, K>(path: impl Into<String>, handler: H) -> H::Output {
        handler.register_action(path.into(), vec![HttpMethod::Options])
    }

    /// Register a `HEAD` handler or build metadata for a string label.
    pub fn head<H: RouteAction<K>, K>(path: impl Into<String>, handler: H) -> H::Output {
        handler.register_action(path.into(), vec![HttpMethod::Head])
    }

    /// Register a route that responds to multiple HTTP methods.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_routing::RouteFacade as Route;
    /// use rf_routing::HttpMethod;
    ///
    /// Route::match_methods(
    ///     vec![HttpMethod::Get, HttpMethod::Post],
    ///     "/users",
    ///     "UserController@handle"
    /// );
    /// ```
    pub fn match_methods<H: RouteAction<K>, K>(
        methods: Vec<HttpMethod>,
        path: impl Into<String>,
        handler: H,
    ) -> H::Output {
        handler.register_action(path.into(), methods)
    }

    /// Register a route that responds to any HTTP method.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_routing::RouteFacade as Route;
    ///
    /// Route::any("/fallback", "FallbackController@handle");
    /// ```
    pub fn any<H: RouteAction<K>, K>(path: impl Into<String>, handler: H) -> H::Output {
        handler.register_action(
            path.into(),
            vec![
                HttpMethod::Get,
                HttpMethod::Post,
                HttpMethod::Put,
                HttpMethod::Patch,
                HttpMethod::Delete,
                HttpMethod::Options,
            ],
        )
    }

    /// Create a route group for organizing routes with shared configuration.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_routing::RouteFacade as Route;
    ///
    /// Route::group()
    ///     .prefix("/api")
    ///     .middleware("auth")
    ///     .routes(|group| {
    ///         group.get("/users", "UserController@index");
    ///         group.post("/users", "UserController@store");
    ///     });
    /// ```
    pub fn group() -> GroupBuilder {
        GroupBuilder::new()
    }

    /// Define a group whose bare action names resolve to this controller.
    pub fn controller(name: impl Into<String>) -> GroupBuilder {
        GroupBuilder::new().controller(name)
    }

    /// Register RESTful resource routes for a controller.
    ///
    /// This generates the standard RESTful routes:
    /// - GET /resource - index
    /// - GET /resource/create - create
    /// - POST /resource - store
    /// - GET /resource/{id} - show
    /// - GET /resource/{id}/edit - edit
    /// - PUT/PATCH /resource/{id} - update
    /// - DELETE /resource/{id} - destroy
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_routing::RouteFacade as Route;
    ///
    /// Route::resource("posts", "PostController");
    /// ```
    pub fn resource(resource: impl Into<String>, controller: impl Into<String>) {
        let resource = resource.into();
        let controller = controller.into();

        // Index
        Self::get(format!("/{}", resource), format!("{controller}@index"))
            .name(format!("{}.index", resource));

        // Create
        Self::get(
            format!("/{}/create", resource),
            format!("{controller}@create"),
        )
        .name(format!("{}.create", resource));

        // Store
        Self::post(format!("/{}", resource), format!("{controller}@store"))
            .name(format!("{}.store", resource));

        // Show
        Self::get(
            format!("/{}/{{id}}", resource),
            format!("{controller}@show"),
        )
        .name(format!("{}.show", resource));

        // Edit
        Self::get(
            format!("/{}/{{id}}/edit", resource),
            format!("{controller}@edit"),
        )
        .name(format!("{}.edit", resource));

        // Update
        Self::put(
            format!("/{}/{{id}}", resource),
            format!("{controller}@update"),
        )
        .name(format!("{}.update", resource));
        Self::patch(
            format!("/{}/{{id}}", resource),
            format!("{controller}@update"),
        )
        .name(format!("{}.update.patch", resource));

        // Destroy
        Self::delete(
            format!("/{}/{{id}}", resource),
            format!("{controller}@destroy"),
        )
        .name(format!("{}.destroy", resource));
    }

    /// Register API resource routes (without create/edit).
    ///
    /// This generates routes for API usage (no HTML forms):
    /// - GET /resource - index
    /// - POST /resource - store
    /// - GET /resource/{id} - show
    /// - PUT/PATCH /resource/{id} - update
    /// - DELETE /resource/{id} - destroy
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_routing::RouteFacade as Route;
    ///
    /// Route::api_resource("posts", "PostController");
    /// ```
    pub fn api_resource(resource: impl Into<String>, controller: impl Into<String>) {
        let resource = resource.into();
        let controller = controller.into();

        // Index
        Self::get(format!("/{}", resource), format!("{controller}@index"))
            .name(format!("{}.index", resource));

        // Store
        Self::post(format!("/{}", resource), format!("{controller}@store"))
            .name(format!("{}.store", resource));

        // Show
        Self::get(
            format!("/{}/{{id}}", resource),
            format!("{controller}@show"),
        )
        .name(format!("{}.show", resource));

        // Update
        Self::put(
            format!("/{}/{{id}}", resource),
            format!("{controller}@update"),
        )
        .name(format!("{}.update", resource));
        Self::patch(
            format!("/{}/{{id}}", resource),
            format!("{controller}@update"),
        )
        .name(format!("{}.update.patch", resource));

        // Destroy
        Self::delete(
            format!("/{}/{{id}}", resource),
            format!("{controller}@destroy"),
        )
        .name(format!("{}.destroy", resource));
    }

    /// Configure a singleton controller. Call `register` after adding its options.
    pub fn singleton(
        name: impl Into<String>,
        controller: impl Into<String>,
    ) -> super::SingletonResource {
        super::SingletonResource::new(name.into(), controller.into(), false)
    }

    /// Configure a singleton controller for an API, without HTML create and edit forms.
    pub fn api_singleton(
        name: impl Into<String>,
        controller: impl Into<String>,
    ) -> super::SingletonResource {
        super::SingletonResource::new(name.into(), controller.into(), true)
    }

    /// Register a redirect route.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_routing::RouteFacade as Route;
    ///
    /// Route::redirect("/old-path", "/new-path");
    /// ```
    pub fn redirect(from: impl Into<String>, to: impl Into<String>) -> FacadeRouteBuilder {
        FacadeRouteBuilder::new(from, vec![HttpMethod::Get]).metadata("redirect", to.into())
    }

    /// Register a permanent redirect route (301).
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_routing::RouteFacade as Route;
    ///
    /// Route::permanent_redirect("/old-path", "/new-path");
    /// ```
    pub fn permanent_redirect(
        from: impl Into<String>,
        to: impl Into<String>,
    ) -> FacadeRouteBuilder {
        FacadeRouteBuilder::new(from, vec![HttpMethod::Get])
            .metadata("redirect", to.into())
            .metadata("status", "301")
    }

    /// Register a view route (renders a view without a controller).
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_routing::RouteFacade as Route;
    ///
    /// Route::view("/about", "about");
    /// ```
    pub fn view(path: impl Into<String>, view: impl Into<String>) -> FacadeRouteBuilder {
        FacadeRouteBuilder::new(path, vec![HttpMethod::Get]).metadata("view", view.into())
    }

    /// Start a middleware group without closures.
    ///
    /// This is an alternative syntax that avoids the `||` closure syntax
    /// which is difficult to type on German keyboards.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_routing::RouteFacade as Route;
    ///
    /// // Instead of: Route::middleware(&["auth"]).group(|| { ... });
    /// // Use this:
    /// Route::middleware(&["auth"])
    ///     .add(Route::post("/posts", "PostController@store"))
    ///     .add(Route::put("/posts/{id}", "PostController@update"))
    ///     .add(Route::delete("/posts/{id}", "PostController@destroy"));
    /// ```
    pub fn middleware(middleware: &[&str]) -> MiddlewareGroupBuilder {
        MiddlewareGroupBuilder::new(middleware)
    }

    /// Create a protected route group (shortcut for auth middleware).
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_routing::RouteFacade as Route;
    ///
    /// Route::protected()
    ///     .add(Route::post("/posts", "PostController@store"))
    ///     .add(Route::delete("/posts/{id}", "PostController@destroy"));
    /// ```
    pub fn protected() -> MiddlewareGroupBuilder {
        MiddlewareGroupBuilder::new(&["auth"])
    }

    /// Create an API route group (with api middleware and /api prefix).
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_routing::RouteFacade as Route;
    ///
    /// Route::api()
    ///     .add(Route::get("/users", "UserController@index"))
    ///     .add(Route::post("/users", "UserController@store"));
    /// // Routes will be: /api/users
    /// ```
    pub fn api() -> MiddlewareGroupBuilder {
        MiddlewareGroupBuilder::new(&["api"]).with_prefix("/api")
    }
}

/// Builder for middleware groups without closure syntax.
///
/// This provides an alternative to the closure-based `group()` method,
/// avoiding the `||` syntax which is difficult on German keyboards.
pub struct MiddlewareGroupBuilder {
    middleware: Vec<String>,
    prefix: Option<String>,
    routes: Vec<FacadeRouteBuilder>,
}

impl MiddlewareGroupBuilder {
    /// Create a new middleware group builder.
    pub fn new(middleware: &[&str]) -> Self {
        Self {
            middleware: middleware.iter().map(|s| s.to_string()).collect(),
            prefix: None,
            routes: Vec::new(),
        }
    }

    /// Set a prefix for all routes in this group.
    pub fn with_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.prefix = Some(prefix.into());
        self
    }

    /// Add a route to this middleware group.
    ///
    /// The middleware will be automatically applied to the route.
    #[allow(clippy::should_implement_trait)]
    pub fn add(mut self, mut route: FacadeRouteBuilder) -> Self {
        // Apply prefix if set
        if let Some(ref prefix) = self.prefix {
            route = route.with_prefix(prefix);
        }

        // Apply middleware
        for mw in &self.middleware {
            route = route.middleware(mw);
        }

        // Route will auto-register on drop, just push to track
        self.routes.push(route);
        self
    }

    /// Add multiple routes at once.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_routing::RouteFacade as Route;
    ///
    /// Route::middleware(&["auth"]).add_all(vec![
    ///     Route::post("/posts", "PostController@store"),
    ///     Route::put("/posts/{id}", "PostController@update"),
    /// ]);
    /// ```
    pub fn add_all(mut self, routes: Vec<FacadeRouteBuilder>) -> Self {
        for route in routes {
            self = self.add(route);
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facade::registry::global_router;

    #[test]
    fn test_route_get() {
        let builder = Route::get("/users", "handler".to_string());
        let route = builder.into_route();

        assert_eq!(route.uri, "/users");
        assert_eq!(route.methods.len(), 1);
        assert_eq!(route.methods[0], HttpMethod::Get);
    }

    #[test]
    fn test_route_post() {
        let builder = Route::post("/users", "handler".to_string());
        let route = builder.into_route();

        assert_eq!(route.uri, "/users");
        assert_eq!(route.methods[0], HttpMethod::Post);
    }

    #[test]
    fn test_route_put() {
        let builder = Route::put("/users/{id}", "handler".to_string());
        let route = builder.into_route();

        assert_eq!(route.methods[0], HttpMethod::Put);
    }

    #[test]
    fn test_route_patch() {
        let builder = Route::patch("/users/{id}", "handler".to_string());
        let route = builder.into_route();

        assert_eq!(route.methods[0], HttpMethod::Patch);
    }

    #[test]
    fn test_route_delete() {
        let builder = Route::delete("/users/{id}", "handler".to_string());
        let route = builder.into_route();

        assert_eq!(route.methods[0], HttpMethod::Delete);
    }

    #[test]
    fn test_route_options() {
        let builder = Route::options("/users", "handler".to_string());
        let route = builder.into_route();

        assert_eq!(route.methods[0], HttpMethod::Options);
    }

    #[test]
    fn test_route_match_methods() {
        let builder = Route::match_methods(
            vec![HttpMethod::Get, HttpMethod::Post],
            "/users",
            "handler".to_string(),
        );
        let route = builder.into_route();

        assert_eq!(route.methods.len(), 2);
        assert!(route.methods.contains(&HttpMethod::Get));
        assert!(route.methods.contains(&HttpMethod::Post));
    }

    #[test]
    fn test_route_any() {
        let builder = Route::any("/fallback", "handler".to_string());
        let route = builder.into_route();

        assert_eq!(route.methods.len(), 6);
    }

    #[test]
    fn test_route_with_name() {
        let builder = Route::get("/users", "handler".to_string()).name("users.index");
        let route = builder.into_route();

        assert_eq!(route.name, Some("users.index".to_string()));
    }

    #[test]
    fn test_route_with_middleware() {
        let builder = Route::get("/users", "handler".to_string())
            .middleware("auth")
            .middleware("throttle");
        let route = builder.into_route();

        assert_eq!(route.middleware.len(), 2);
    }

    #[test]
    fn test_route_redirect() {
        let builder = Route::redirect("/old", "/new");
        let route = builder.into_route();

        assert_eq!(route.metadata("redirect"), Some(&"/new".to_string()));
    }

    #[test]
    fn test_route_permanent_redirect() {
        let builder = Route::permanent_redirect("/old", "/new");
        let route = builder.into_route();

        assert_eq!(route.metadata("redirect"), Some(&"/new".to_string()));
        assert_eq!(route.metadata("status"), Some(&"301".to_string()));
    }

    #[test]
    fn test_route_view() {
        let builder = Route::view("/about", "about");
        let route = builder.into_route();

        assert_eq!(route.metadata("view"), Some(&"about".to_string()));
    }

    #[test]
    fn test_route_resource() {
        // Clear any existing routes
        let _guard = crate::facade::registry::test_registry();

        Route::resource("posts", "PostController");

        let routes = global_router().routes();

        // Should have 8 routes (index, create, store, show, edit, update, patch update, destroy)
        assert_eq!(routes.len(), 8);
        assert_eq!(
            global_router()
                .get_route("posts.index")
                .unwrap()
                .metadata("handler")
                .unwrap(),
            "PostController@index"
        );

        // Check some route names
        let names: Vec<Option<String>> = routes.iter().map(|r| r.name.clone()).collect();
        assert!(names.contains(&Some("posts.index".to_string())));
        assert!(names.contains(&Some("posts.store".to_string())));
        assert!(names.contains(&Some("posts.show".to_string())));
    }

    #[test]
    fn test_route_api_resource() {
        let _guard = crate::facade::registry::test_registry();

        Route::api_resource("users", "UserController");

        let routes = global_router().routes();

        // Should have 6 routes (index, store, show, update, patch update, destroy)
        // No create or edit routes
        assert_eq!(routes.len(), 6);

        let names: Vec<Option<String>> = routes.iter().map(|r| r.name.clone()).collect();
        assert!(names.contains(&Some("users.index".to_string())));
        assert!(!names.contains(&Some("users.create".to_string())));
        assert!(!names.contains(&Some("users.edit".to_string())));
    }
}
