use axum::{
    extract::{Path, Request, State},
    http::{header, StatusCode},
    middleware::Next,
    response::{Html, IntoResponse, Response},
    Extension, Router,
};
use rf_route_facade::{global_router, DomainParams, GlobalRouter, HandlerFunc, Route};
use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

async fn guard(request: Request, next: Next) -> Response {
    if request.headers().get("x-test-user").is_none() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert("x-guard", "outer".parse().unwrap());
    response
}

async fn request(address: SocketAddr, method: &str, path: &str, host: &str, user: bool) -> String {
    let mut stream = TcpStream::connect(address).await.unwrap();
    let header = if user { "X-Test-User: fixture\r\n" } else { "" };
    let request = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\n{header}Connection: close\r\nContent-Length: 0\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    response
}

#[tokio::test]
async fn facade_dispatches_nested_routes_domains_views_and_redirects_on_a_tcp_socket() {
    let registry = global_router();
    registry.clear();
    Route::controller("UserController")
        .prefix("api/")
        .middleware("auth")
        .name("api.")
        .routes(|group| {
            group
                .group()
                .prefix("v1")
                .name("v1.")
                .domain("API.example.com")
                .routes(|nested| {
                    nested.get("users/{id}", "show").name("users.show");
                    nested.post("users", "store").name("users.store");
                });
        });
    // Typed routes and string bindings must use the same router. The
    // constrained controller must win on its host regardless of registration order.
    rf_routing::get("/api/v1/users/{id}", || async { "public" });
    rf_routing::RouteFacade::get("/shared", "shared.index").name("shared.index");
    rf_routing::post("/shared", || async { "posted" });
    Route::redirect("/old", "/about");
    Route::permanent_redirect("/legacy", "/about");
    Route::view("/about", "about");
    Route::match_methods(
        vec![
            rf_route_facade::HttpMethod::Post,
            rf_route_facade::HttpMethod::Delete,
        ],
        "/action",
        "action",
    );
    registry.bind("UserController@show", |Path(id): Path<u32>| async move {
        format!("user {id}")
    });
    registry.bind("UserController@store", || async { StatusCode::CREATED });
    Route::registry().bind("shared.index", || async { "shared" });
    registry.bind_handler(
        "action",
        HandlerFunc::new(|req: Request| async move { req.method().to_string() }),
    );
    registry.bind_view("about", || async { Html("<h1>About</h1>") });

    let missing = registry.try_build_router::<()>().unwrap_err();
    assert!(missing.to_string().contains("unbound middleware"));
    registry.bind_middleware("auth", guard);
    let app: Router = Route::router().unwrap();
    let _: Router<u16> = registry.build_router();
    assert_eq!(registry.get_route("shared.index").unwrap().uri, "/shared");
    registry.clear(); // Serving uses a complete snapshot even if the registry is later cleared.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let api = "api.example.com:8080";
    assert!(request(addr, "GET", "/shared", api, false)
        .await
        .ends_with("shared"));
    assert!(request(addr, "POST", "/shared", api, false)
        .await
        .ends_with("posted"));
    let path = "/api/v1/users/42";
    let reply = request(addr, "GET", path, api, true).await;
    assert!(
        reply.starts_with("HTTP/1.1 200") && reply.ends_with("user 42"),
        "{reply}"
    );
    assert!(reply.to_lowercase().contains("x-guard: outer"));
    assert!(request(addr, "GET", path, api, false)
        .await
        .starts_with("HTTP/1.1 401"));
    assert!(request(addr, "GET", path, "public.example.com", false)
        .await
        .ends_with("public"));
    assert!(request(addr, "POST", "/api/v1/users", api, true)
        .await
        .starts_with("HTTP/1.1 201"));
    assert!(
        request(addr, "POST", "/api/v1/users", "elsewhere.test", true)
            .await
            .starts_with("HTTP/1.1 404")
    );
    assert!(request(addr, "DELETE", path, api, true)
        .await
        .starts_with("HTTP/1.1 405"));
    for method in ["POST", "DELETE"] {
        assert!(request(addr, method, "/action", api, false)
            .await
            .ends_with(method));
    }
    for (path, status) in [("/old", "302"), ("/legacy", "301")] {
        let reply = request(addr, "GET", path, api, false).await;
        assert!(reply.starts_with(&format!("HTTP/1.1 {status}")));
        assert!(reply.to_lowercase().contains("location: /about"));
    }
    let about = request(addr, "GET", "/about", api, false).await;
    assert!(about.ends_with("<h1>About</h1>"));
    assert!(about
        .to_lowercase()
        .contains(&format!("{}: text/html", header::CONTENT_TYPE)));
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}

#[test]
fn invalid_paths_duplicate_routes_and_unresolved_bindings_are_startup_errors() {
    let build = |paths: &[&str]| {
        let router = GlobalRouter::new();
        router.bind("ok", || async { "ok" });
        for path in paths {
            router.register_route(Route::get(*path, "ok").into_route());
        }
        router.try_build_router::<()>()
    };
    for paths in [
        vec!["missing-slash"],
        vec!["/invalid/{id"],
        vec!["/:id"],
        vec!["/one", "/one"],
        vec!["/user/{id}", "/user/{name}"],
    ] {
        assert!(build(&paths).is_err(), "{paths:?}");
    }
    let router = GlobalRouter::new();
    router.register_route(Route::get("/users", "missing").into_route());
    assert!(router
        .try_build_router::<()>()
        .unwrap_err()
        .to_string()
        .contains("unbound handler"));
    router.clear();
    router.register_route(Route::redirect("/old", "/new\r\nAnother: header").into_route());
    assert!(router.try_build_router::<()>().is_err());
}

#[derive(Clone)]
struct Tenant(&'static str);

#[derive(Clone)]
struct Post(&'static str);

#[tokio::test]
async fn facade_dispatches_scoped_models_constraints_and_middleware_groups_on_tcp() {
    let registry = GlobalRouter::new();
    let lookups = Arc::new(AtomicUsize::new(0));
    registry.bind_middleware(
        "browser_auth",
        |mut request: Request, next: Next| async move {
            if request.headers().get("x-test-user").is_none() {
                return StatusCode::UNAUTHORIZED.into_response();
            }
            request.extensions_mut().insert(Tenant("team"));
            next.run(request).await
        },
    );
    registry.bind_middleware_parameters(
        "permission",
        |args, request: Request, next: Next| async move {
            let valid = request.extensions().get::<Tenant>().is_some()
                && args.iter().map(String::as_str).eq(["post", "read"]);
            if !valid {
                return StatusCode::FORBIDDEN.into_response();
            }
            next.run(request).await
        },
    );
    registry.bind_scoped_model("post_by_slug", {
        let lookups = lookups.clone();
        move |params, extensions| {
            let lookups = lookups.clone();
            async move {
                lookups.fetch_add(1, Ordering::SeqCst);
                let tenant = extensions.get::<Tenant>().ok_or(StatusCode::UNAUTHORIZED)?;
                let model = match (params["tenant"].as_str(), params["slug"].as_str()) {
                    (scope, "welcome") if scope == tenant.0 => Some(Post("Tenant welcome")),
                    _ => None,
                };
                Ok::<_, StatusCode>(model)
            }
        }
    });
    registry.bind_middleware_group("browser", ["browser_auth"]);
    registry.bind_middleware_group(
        "can_read_posts",
        ["browser", "permission:post,read", "post_by_slug"],
    );
    registry.bind_with_state(
        "Posts@show",
        |State(prefix): State<&'static str>, Extension(post): Extension<Post>| async move {
            format!("{prefix}: {}", post.0)
        },
        "Post",
    );
    registry.bind(
        "Docs@show",
        |Path(params): Path<HashMap<String, String>>| async move {
            params
                .get("topic")
                .cloned()
                .unwrap_or_else(|| "docs index".into())
        },
    );
    registry.register_route(
        Route::get("/tenants/{tenant}/posts/{slug}", "Posts@show")
            .middleware("can_read_posts")
            .middleware("browser")
            .where_param("tenant", "[a-z]+")
            .where_param("slug", "[a-z]+(?:-[a-z]+)*")
            .into_route(),
    );
    registry.register_route(
        Route::get("/docs/{topic?}", "Docs@show")
            .name("docs.show")
            .middleware("browser")
            .without_middleware("browser_auth")
            .where_param("topic", "[a-z]+")
            .into_route(),
    );

    registry.bind(
        "Tenant@show",
        |Extension(domain): Extension<DomainParams>| async move {
            format!("tenant {}", domain.get("account").unwrap())
        },
    );
    registry.bind("Global@show", || async { "primary host" });
    registry.register_route(
        Route::get("/hosted", "Tenant@show")
            .domain("{account}.example.test")
            .into_route(),
    );
    registry.register_route(
        Route::get("/hosted", "Global@show")
            .domain("www.example.test")
            .into_route(),
    );

    let app = registry.try_build_router::<()>().unwrap();
    let urls = registry.url_generator("https://example.test", "test signing key");
    assert_eq!(
        urls.absolute_route("docs.show", &HashMap::new()).as_deref(),
        Some("https://example.test/docs")
    );
    assert_eq!(
        urls.absolute_route(
            "docs.show",
            &rf_routing::route_params!("topic" => "routing", "tab" => "reference")
        )
        .as_deref(),
        Some("https://example.test/docs/routing?tab=reference")
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let host = "localhost";
    let success = "/tenants/team/posts/welcome";
    assert!(request(addr, "GET", success, host, false)
        .await
        .starts_with("HTTP/1.1 401"));
    assert!(
        request(addr, "GET", "/tenants/team/posts/a%2Fb", host, true)
            .await
            .starts_with("HTTP/1.1 404")
    );
    assert_eq!(lookups.load(Ordering::SeqCst), 0);
    assert!(
        request(addr, "GET", "/tenants/other/posts/welcome", host, true)
            .await
            .starts_with("HTTP/1.1 404")
    );
    let reply = request(addr, "GET", success, host, true).await;
    assert!(reply.ends_with("Post: Tenant welcome"), "{reply}");
    assert_eq!(lookups.load(Ordering::SeqCst), 2);
    assert!(request(addr, "GET", "/docs", host, false)
        .await
        .ends_with("docs index"));
    assert!(request(addr, "GET", "/docs/routing", host, false)
        .await
        .ends_with("routing"));
    assert!(request(addr, "GET", "/docs/42", host, false)
        .await
        .starts_with("HTTP/1.1 404"));
    assert!(
        request(addr, "GET", "/hosted", "team.EXAMPLE.test:443", false)
            .await
            .ends_with("tenant team")
    );
    assert!(request(addr, "GET", "/hosted", "www.example.test", false)
        .await
        .ends_with("primary host"));
    assert!(
        request(addr, "GET", "/hosted", "a.team.example.test", false)
            .await
            .starts_with("HTTP/1.1 404")
    );
    server.abort();
}

#[test]
fn invalid_middleware_expansions_and_optional_routes_fail_at_startup() {
    let registry = GlobalRouter::new();
    registry.bind("index", || async { "ok" });
    registry.bind_middleware_group("first", ["second"]);
    registry.bind_middleware_group("second", ["first"]);
    registry.register_route(Route::get("/a", "index").middleware("first").into_route());
    assert!(registry
        .try_build_router::<()>()
        .unwrap_err()
        .to_string()
        .contains("cyclic"));

    for route in [
        Route::get("/a/{part?}/end", "index"),
        Route::get("/a/{part}", "index").where_param("unknown", "[0-9]+"),
        Route::get("/a/{part}", "index").where_param("part", "["),
    ] {
        let registry = GlobalRouter::new();
        registry.bind("index", || async { "ok" });
        registry.register_route(route.into_route());
        assert!(registry.try_build_router::<()>().is_err());
    }
}
