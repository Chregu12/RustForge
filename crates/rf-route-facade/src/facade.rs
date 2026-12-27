//! Compatibility re-exports from the shared RustForge route registry.

pub use rf_routing::facade::route::*;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::global_router;
    use rf_routing::HttpMethod;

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
        let _guard = crate::registry::test_registry();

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
        let _guard = crate::registry::test_registry();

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
