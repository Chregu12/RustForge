//! Route group functionality for the facade.
//!
//! This module provides a fluent API for defining route groups with
//! shared configuration like prefixes, middleware, and names.

use crate::facade::builder::{join_path, FacadeRouteBuilder};
use crate::facade::registry::global_router;
use crate::HttpMethod;

/// Builder for creating route groups with shared configuration.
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
pub struct GroupBuilder {
    prefix: Option<String>,
    middleware: Vec<String>,
    name: Option<String>,
    domain: Option<String>,
    controller: Option<String>,
}

impl GroupBuilder {
    /// Create a new group builder.
    pub fn new() -> Self {
        Self {
            prefix: None,
            middleware: Vec::new(),
            name: None,
            domain: None,
            controller: None,
        }
    }

    /// Set the prefix for all routes in this group.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_routing::RouteFacade as Route;
    ///
    /// Route::group()
    ///     .prefix("/api")
    ///     .routes(|group| {
    ///         // Routes here will have /api prefix
    ///     });
    /// ```
    pub fn prefix(mut self, prefix: impl Into<String>) -> Self {
        self.prefix = Some(join_path(
            self.prefix.as_deref().unwrap_or_default(),
            &prefix.into(),
        ));
        self
    }

    /// Add middleware to all routes in this group.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_routing::RouteFacade as Route;
    ///
    /// Route::group()
    ///     .middleware("auth")
    ///     .middleware("throttle")
    ///     .routes(|group| {
    ///         // Routes here will have auth and throttle middleware
    ///     });
    /// ```
    pub fn middleware(mut self, middleware: impl Into<String>) -> Self {
        self.middleware.push(middleware.into());
        self
    }

    /// Set the name prefix for all routes in this group.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_routing::RouteFacade as Route;
    ///
    /// Route::group()
    ///     .name("api.")
    ///     .routes(|group| {
    ///         group.get("/users", "UserController@index")
    ///             .name("users"); // Will be named "api.users"
    ///     });
    /// ```
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name
            .get_or_insert_with(String::new)
            .push_str(&name.into());
        self
    }

    /// Set the domain constraint for all routes in this group.
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use rf_routing::RouteFacade as Route;
    ///
    /// Route::group()
    ///     .domain("api.example.com")
    ///     .routes(|group| {
    ///         // Routes here will only match on api.example.com
    ///     });
    /// ```
    pub fn domain(mut self, domain: impl Into<String>) -> Self {
        self.domain = Some(domain.into());
        self
    }

    /// Set the controller for shorthand action names within this group.
    pub fn controller(mut self, name: impl Into<String>) -> Self {
        self.controller = Some(name.into());
        self
    }

    /// Define the routes within this group.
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
    ///         group.get("/users", "UserController@index")
    ///             .name("users.index");
    ///         group.post("/users", "UserController@store")
    ///             .name("users.store");
    ///     });
    /// ```
    pub fn routes<F>(self, callback: F)
    where
        F: FnOnce(&mut RouteGroupFacade),
    {
        let mut facade = RouteGroupFacade {
            prefix: self.prefix,
            middleware: self.middleware.clone(),
            name: self.name,
            domain: self.domain,
            controller: self.controller,
        };

        // Register the group
        if let Some(ref prefix) = facade.prefix {
            global_router().register_group(prefix.clone());
        }

        // Register middleware for the group
        if !self.middleware.is_empty() {
            if let Some(ref prefix) = facade.prefix {
                global_router().register_middleware(prefix.clone(), self.middleware);
            }
        }

        callback(&mut facade);
    }
}

impl Default for GroupBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// Facade for defining routes within a group.
///
/// This struct is passed to the closure in `GroupBuilder::routes()`.
pub struct RouteGroupFacade {
    prefix: Option<String>,
    middleware: Vec<String>,
    name: Option<String>,
    domain: Option<String>,
    controller: Option<String>,
}

impl RouteGroupFacade {
    /// Register a GET route within the group.
    pub fn get(&self, path: impl Into<String>, handler: impl Into<String>) -> FacadeRouteBuilder {
        self.apply_group_config(
            FacadeRouteBuilder::new(path, vec![HttpMethod::Get]),
            handler,
        )
    }

    /// Register a POST route within the group.
    pub fn post(&self, path: impl Into<String>, handler: impl Into<String>) -> FacadeRouteBuilder {
        self.apply_group_config(
            FacadeRouteBuilder::new(path, vec![HttpMethod::Post]),
            handler,
        )
    }

    /// Register a PUT route within the group.
    pub fn put(&self, path: impl Into<String>, handler: impl Into<String>) -> FacadeRouteBuilder {
        self.apply_group_config(
            FacadeRouteBuilder::new(path, vec![HttpMethod::Put]),
            handler,
        )
    }

    /// Register a PATCH route within the group.
    pub fn patch(&self, path: impl Into<String>, handler: impl Into<String>) -> FacadeRouteBuilder {
        self.apply_group_config(
            FacadeRouteBuilder::new(path, vec![HttpMethod::Patch]),
            handler,
        )
    }

    /// Register a DELETE route within the group.
    pub fn delete(
        &self,
        path: impl Into<String>,
        handler: impl Into<String>,
    ) -> FacadeRouteBuilder {
        self.apply_group_config(
            FacadeRouteBuilder::new(path, vec![HttpMethod::Delete]),
            handler,
        )
    }

    /// Register an OPTIONS route within the group.
    pub fn options(
        &self,
        path: impl Into<String>,
        handler: impl Into<String>,
    ) -> FacadeRouteBuilder {
        self.apply_group_config(
            FacadeRouteBuilder::new(path, vec![HttpMethod::Options]),
            handler,
        )
    }

    /// Register a route that responds to multiple HTTP methods.
    pub fn match_methods(
        &self,
        methods: Vec<HttpMethod>,
        path: impl Into<String>,
        handler: impl Into<String>,
    ) -> FacadeRouteBuilder {
        self.apply_group_config(FacadeRouteBuilder::new(path, methods), handler)
    }

    /// Register a route that responds to any HTTP method.
    pub fn any(&self, path: impl Into<String>, handler: impl Into<String>) -> FacadeRouteBuilder {
        self.apply_group_config(
            FacadeRouteBuilder::new(
                path,
                vec![
                    HttpMethod::Get,
                    HttpMethod::Post,
                    HttpMethod::Put,
                    HttpMethod::Patch,
                    HttpMethod::Delete,
                    HttpMethod::Options,
                ],
            ),
            handler,
        )
    }

    fn apply_group_config(
        &self,
        mut builder: FacadeRouteBuilder,
        handler: impl Into<String>,
    ) -> FacadeRouteBuilder {
        if let Some(prefix) = &self.prefix {
            builder = builder.with_prefix(prefix);
        }
        builder
            .route
            .middleware
            .extend(self.middleware.iter().cloned());
        builder.name_prefix = self.name.clone().unwrap_or_default();
        if let Some(domain) = &self.domain {
            builder = builder.domain(domain);
        }
        let handler = handler.into();
        let handler = match &self.controller {
            Some(controller) if !handler.contains('@') => format!("{controller}@{handler}"),
            _ => handler,
        };
        builder.metadata("handler", handler)
    }

    /// Create a nested group.
    pub fn group(&self) -> GroupBuilder {
        let mut builder = GroupBuilder::new();

        if let Some(ref prefix) = self.prefix {
            builder = builder.prefix(prefix.clone());
        }

        for mw in &self.middleware {
            builder = builder.middleware(mw.clone());
        }

        if let Some(ref name) = self.name {
            builder = builder.name(name.clone());
        }

        if let Some(ref domain) = self.domain {
            builder = builder.domain(domain.clone());
        }

        if let Some(ref controller) = self.controller {
            builder = builder.controller(controller.clone());
        }

        builder
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facade::registry::global_router;

    #[test]
    fn test_group_builder_new() {
        let builder = GroupBuilder::new();
        assert!(builder.prefix.is_none());
        assert!(builder.middleware.is_empty());
        assert!(builder.name.is_none());
    }

    #[test]
    fn test_group_builder_prefix() {
        let builder = GroupBuilder::new().prefix("/api");
        assert_eq!(builder.prefix, Some("/api".to_string()));
    }

    #[test]
    fn test_group_builder_middleware() {
        let builder = GroupBuilder::new()
            .middleware("auth")
            .middleware("throttle");
        assert_eq!(builder.middleware.len(), 2);
    }

    #[test]
    fn test_group_builder_name() {
        let builder = GroupBuilder::new().name("api.");
        assert_eq!(builder.name, Some("api.".to_string()));
    }

    #[test]
    fn test_group_builder_domain() {
        let builder = GroupBuilder::new().domain("api.example.com");
        assert_eq!(builder.domain, Some("api.example.com".to_string()));
    }

    #[test]
    fn test_group_routes() {
        let _guard = crate::facade::registry::test_registry();

        GroupBuilder::new()
            .prefix("/api")
            .middleware("auth")
            .routes(|group| {
                group.get("/users", "handler".to_string()).name("users");
                group.post("/posts", "handler".to_string()).name("posts");
            });

        let routes = global_router().routes();
        assert_eq!(routes.len(), 2);

        // Check that routes have the prefix
        let uris: Vec<String> = routes.iter().map(|r| r.uri.clone()).collect();
        assert!(uris.contains(&"/api/users".to_string()));
        assert!(uris.contains(&"/api/posts".to_string()));
    }

    #[test]
    fn test_group_applies_middleware() {
        let _guard = crate::facade::registry::test_registry();

        GroupBuilder::new().middleware("auth").routes(|group| {
            group.get("/users", "handler".to_string());
        });

        let routes = global_router().routes();
        assert!(!routes.is_empty());

        // Routes should have the group middleware
        assert!(routes[0].has_middleware("auth"));
    }

    #[test]
    fn test_nested_groups() {
        let _guard = crate::facade::registry::test_registry();
        GroupBuilder::new()
            .prefix("api/")
            .name("api.")
            .middleware("auth")
            .routes(|group| {
                group
                    .group()
                    .prefix("/v1")
                    .name("v1.")
                    .middleware("throttle")
                    .routes(|nested| {
                        nested
                            .get("users/{id}", "UserController@show")
                            .name("users.show");
                    });
            });
        let router = global_router();
        assert_eq!(router.routes().len(), 1);
        let route = router.get_route("api.v1.users.show").unwrap();
        assert_eq!(route.uri, "/api/v1/users/{id}");
        assert_eq!(route.middleware, vec!["auth", "throttle"]);
        assert_eq!(route.metadata("handler").unwrap(), "UserController@show");
        assert_eq!(
            router
                .url(
                    "api.v1.users.show",
                    &std::collections::HashMap::from([("id".into(), "4".into())])
                )
                .as_deref(),
            Some("/api/v1/users/4")
        );
    }

    #[test]
    fn test_group_facade_http_methods() {
        let facade = RouteGroupFacade {
            prefix: None,
            middleware: vec![],
            name: None,
            domain: None,
            controller: None,
        };

        // Test all HTTP methods
        let get_route = facade.get("/test", "handler".to_string()).into_route();
        assert_eq!(get_route.methods[0], HttpMethod::Get);

        let post_route = facade.post("/test", "handler".to_string()).into_route();
        assert_eq!(post_route.methods[0], HttpMethod::Post);

        let put_route = facade.put("/test", "handler".to_string()).into_route();
        assert_eq!(put_route.methods[0], HttpMethod::Put);

        let patch_route = facade.patch("/test", "handler".to_string()).into_route();
        assert_eq!(patch_route.methods[0], HttpMethod::Patch);

        let delete_route = facade.delete("/test", "handler".to_string()).into_route();
        assert_eq!(delete_route.methods[0], HttpMethod::Delete);
    }
}
