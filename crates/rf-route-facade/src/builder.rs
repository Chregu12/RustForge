//! Compatibility re-exports from the shared RustForge route registry.

pub use rf_routing::facade::builder::*;

#[cfg(test)]
mod tests {
    use super::*;
    use rf_routing::HttpMethod;

    #[test]
    fn test_route_builder_new() {
        let builder = FacadeRouteBuilder::new("/users", vec![HttpMethod::Get]);
        let route = builder.into_route();

        assert_eq!(route.uri, "/users");
        assert_eq!(route.methods.len(), 1);
        assert_eq!(route.methods[0], HttpMethod::Get);
    }

    #[test]
    fn test_route_builder_name() {
        let builder = FacadeRouteBuilder::new("/users", vec![HttpMethod::Get]).name("users.index");

        let route = builder.into_route();
        assert_eq!(route.name, Some("users.index".to_string()));
    }

    #[test]
    fn test_route_builder_middleware() {
        let builder = FacadeRouteBuilder::new("/users", vec![HttpMethod::Get])
            .middleware("auth")
            .middleware("throttle");

        let route = builder.into_route();
        assert_eq!(route.middleware.len(), 2);
        assert!(route.has_middleware("auth"));
        assert!(route.has_middleware("throttle"));
    }

    #[test]
    fn test_route_builder_with_middleware() {
        let builder = FacadeRouteBuilder::new("/users", vec![HttpMethod::Get])
            .with_middleware(vec!["auth", "throttle", "cors"]);

        let route = builder.into_route();
        assert_eq!(route.middleware.len(), 3);
    }

    #[test]
    fn test_route_builder_group() {
        let builder = FacadeRouteBuilder::new("/users", vec![HttpMethod::Get])
            .group("api")
            .group("v1");

        let route = builder.into_route();
        assert_eq!(route.groups.len(), 2);
        assert!(route.in_group("api"));
        assert!(route.in_group("v1"));
    }

    #[test]
    fn test_route_builder_metadata() {
        let builder = FacadeRouteBuilder::new("/users", vec![HttpMethod::Get])
            .metadata("description", "List all users")
            .metadata("version", "1.0");

        let route = builder.into_route();
        assert_eq!(
            route.metadata("description"),
            Some(&"List all users".to_string())
        );
        assert_eq!(route.metadata("version"), Some(&"1.0".to_string()));
    }

    #[test]
    fn test_route_builder_domain() {
        let builder =
            FacadeRouteBuilder::new("/users", vec![HttpMethod::Get]).domain("api.example.com");

        let route = builder.into_route();
        assert_eq!(
            route.metadata("domain"),
            Some(&"api.example.com".to_string())
        );
    }

    #[test]
    fn test_route_builder_chaining() {
        let builder = FacadeRouteBuilder::new("/users", vec![HttpMethod::Post])
            .name("users.store")
            .middleware("auth")
            .middleware("validate")
            .group("api")
            .metadata("rate_limit", "100")
            .domain("api.example.com");

        let route = builder.into_route();

        assert_eq!(route.name, Some("users.store".to_string()));
        assert_eq!(route.middleware.len(), 2);
        assert_eq!(route.groups.len(), 1);
        assert_eq!(route.metadata.len(), 2);
    }
}
