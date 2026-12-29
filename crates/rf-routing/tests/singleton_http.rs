use axum::{
    extract::{Path, Request},
    http::StatusCode,
    middleware::Next,
    response::IntoResponse,
};
use rf_routing::{ControllerAction, GlobalRouter, RouteFacade};
use std::{collections::HashMap, net::SocketAddr, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

async fn call(
    address: SocketAddr,
    method: &str,
    path: &str,
    host: &str,
    headers: &str,
) -> (u16, String) {
    let request =
        format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n{headers}\r\n");
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    let (headers, body) = response.split_once("\r\n\r\n").unwrap();
    (
        headers.split_whitespace().nth(1).unwrap().parse().unwrap(),
        body.to_owned(),
    )
}

#[tokio::test]
async fn singleton_controller_dispatches_nested_paths_and_action_specific_middleware() {
    use ControllerAction::{Edit, Show, Store};
    let registry = GlobalRouter::new();
    RouteFacade::singleton("settings", "Settings")
        .only([Show, Edit, ControllerAction::Update])
        .middleware("authenticated")
        .without_middleware_for(Show, "authenticated")
        .middleware_for(Edit, "editor")
        .register_with(&registry)
        .unwrap();
    RouteFacade::api_singleton("people.thumbnail", "Thumbnails")
        .parent_parameter("people", "person")
        .creatable()
        .middleware_for(Store, "editor")
        .register_with(&registry)
        .unwrap();

    registry.bind("Settings@show", || async { "settings" });
    registry.bind("Settings@edit", || async { "form" });
    registry.bind("Settings@update", || async { "updated" });
    registry.bind("Thumbnails@show", |Path(person): Path<u64>| async move {
        format!("thumbnail {person}")
    });
    registry.bind("Thumbnails@store", |Path(person): Path<u64>| async move {
        format!("stored for {person}")
    });
    registry.bind("Thumbnails@update", |Path(person): Path<u64>| async move {
        format!("updated for {person}")
    });
    registry.bind("Thumbnails@destroy", |Path(person): Path<u64>| async move {
        format!("removed for {person}")
    });
    registry.bind_middleware("authenticated", |request: Request, next: Next| async move {
        if request
            .headers()
            .get("x-fixture-auth")
            .is_some_and(|value| value == "yes")
        {
            next.run(request).await
        } else {
            StatusCode::UNAUTHORIZED.into_response()
        }
    });
    registry.bind_middleware("editor", |request: Request, next: Next| async move {
        if request
            .headers()
            .get("x-fixture-editor")
            .is_some_and(|value| value == "yes")
        {
            next.run(request).await
        } else {
            StatusCode::FORBIDDEN.into_response()
        }
    });

    assert_eq!(
        registry.url("settings.update", &Default::default()),
        Some("/settings".to_owned())
    );
    assert_eq!(
        registry.url(
            "people.thumbnail.update",
            &HashMap::from([("person".to_owned(), "42".to_owned())])
        ),
        Some("/people/42/thumbnail".to_owned())
    );
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = registry.try_build_router().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let host = "fixture.test";
    let auth = "X-Fixture-Auth: yes\r\n";
    let editor = "X-Fixture-Editor: yes\r\n";
    assert_eq!(
        call(addr, "GET", "/settings", host, "").await,
        (200, "settings".into())
    );
    assert_eq!(call(addr, "GET", "/settings/edit", host, auth).await.0, 403);
    assert_eq!(
        call(
            addr,
            "GET",
            "/settings/edit",
            host,
            &format!("{auth}{editor}")
        )
        .await,
        (200, "form".into())
    );
    for method in ["PUT", "PATCH"] {
        assert_eq!(
            call(addr, method, "/settings", host, auth).await,
            (200, "updated".into())
        );
    }
    assert_eq!(call(addr, "POST", "/settings", host, auth).await.0, 405);
    assert_eq!(call(addr, "GET", "/settings/1", host, auth).await.0, 404);
    assert_eq!(
        call(addr, "GET", "/people/42/thumbnail", host, "").await,
        (200, "thumbnail 42".into())
    );
    assert_eq!(
        call(addr, "POST", "/people/42/thumbnail", host, "").await.0,
        403
    );
    assert_eq!(
        call(addr, "POST", "/people/42/thumbnail", host, editor).await,
        (200, "stored for 42".into())
    );
    assert_eq!(
        call(addr, "DELETE", "/people/42/thumbnail", host, "").await,
        (200, "removed for 42".into())
    );
    assert_eq!(
        call(addr, "GET", "/people/42/thumbnail/create", host, "")
            .await
            .0,
        404
    );
    assert_eq!(
        call(addr, "GET", "/people/42/thumbnail/edit", host, "")
            .await
            .0,
        404
    );
    server.abort();
}

#[tokio::test]
async fn explicit_domain_routes_precede_earlier_generic_routes_over_tcp() {
    let registry = GlobalRouter::new();
    registry.register_route(RouteFacade::get("/status", "fallback").into_route());
    registry.register_route(
        RouteFacade::get("/status", "tenant.status")
            .domain("{tenant}.fixture.test")
            .into_route(),
    );
    registry.bind("fallback", || async { "generic" });
    registry.bind("tenant.status", || async { "tenant" });
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = registry.try_build_router().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    assert_eq!(
        call(addr, "GET", "/status", "named.fixture.test", "").await,
        (200, "tenant".into())
    );
    assert_eq!(
        call(addr, "GET", "/status", "fixture.test", "").await,
        (200, "generic".into())
    );
    server.abort();
}

#[test]
fn invalid_singleton_names_and_mappings_do_not_register_routes() {
    let registry = GlobalRouter::new();
    assert!(RouteFacade::singleton("users..profile", "Profile")
        .register_with(&registry)
        .is_err());
    assert!(RouteFacade::singleton("photos.thumbnail", "Thumbnail")
        .parent_parameter("bogus", "id")
        .register_with(&registry)
        .is_err());
    assert!(registry.routes().is_empty());
}
