//! Compatibility re-exports from the shared RustForge route registry.

pub use rf_routing::facade::group::*;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::global_router;
    use rf_routing::HttpMethod;

    #[test]
    fn test_group_builder_options_reach_shared_routes() {
        let _guard = crate::registry::test_registry();
        GroupBuilder::new()
            .prefix("api/")
            .middleware("auth")
            .name("users.")
            .domain("api.example.test")
            .routes(|group| {
                group.get("test", "handler").name("index");
            });
        let route = rf_routing::global_router()
            .get_route("users.index")
            .unwrap();
        assert_eq!(route.uri, "/api/test");
        assert_eq!(route.metadata("domain").unwrap(), "api.example.test");
        assert!(route.has_middleware("auth"));
    }

    #[test]
    fn test_group_routes() {
        let _guard = crate::registry::test_registry();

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
        let _guard = crate::registry::test_registry();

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
        let _guard = crate::registry::test_registry();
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
        GroupBuilder::new().routes(|facade| {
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
        });
    }
}
