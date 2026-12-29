//! The transport peer, forwarded chain and failure policy through a real Axum socket.
use axum::{middleware, routing::get, Router};
use rf_ratelimit::{MemoryRateLimiter, RateLimitConfig, RateLimitLayer};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

fn route(layer: RateLimitLayer) -> Router {
    Router::new()
        .route("/", get(|| async { "called" }))
        .layer(middleware::from_fn(move |req, next| {
            layer.clone().handle(req, next)
        }))
}

async fn send(server: SocketAddr, path: &str, forwarded: &str) -> String {
    let mut stream = TcpStream::connect(server).await.unwrap();
    let request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nX-Forwarded-For: {forwarded}\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut reply = String::new();
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_string(&mut reply))
        .await
        .unwrap()
        .unwrap();
    reply
}

#[tokio::test]
async fn connection_identity_controls_the_quota_and_failed_checks_can_block_the_route() {
    let limit = || {
        RateLimitLayer::new(Arc::new(MemoryRateLimiter::new(
            RateLimitConfig::per_minute(1),
        )))
    };
    let failing = RateLimitLayer::new(Arc::new(MemoryRateLimiter::new(RateLimitConfig::custom(
        1,
        Duration::ZERO,
    ))));
    let routes = Router::new()
        .nest("/direct", route(limit()))
        .nest(
            "/via",
            route(limit().with_trusted_proxies(["127.0.0.1".parse().unwrap()])),
        )
        .nest("/closed", route(failing.clone().fail_closed()))
        .nest("/open", route(failing));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            routes.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap()
    });
    let first = send(addr, "/direct", "192.0.2.10").await;
    assert!(first.starts_with("HTTP/1.1 200"));
    assert!(first.to_lowercase().contains("x-ratelimit-remaining: 0"));
    let blocked = send(addr, "/direct", "192.0.2.11").await;
    assert!(blocked.starts_with("HTTP/1.1 429"));
    assert!(blocked.to_lowercase().contains("retry-after:"));
    assert!(!blocked.contains("called"));
    for (hop, status) in [
        ("192.0.2.10", 200),
        ("192.0.2.11", 200),
        ("203.0.113.15, 192.0.2.11", 429),
    ] {
        assert!(send(addr, "/via", hop)
            .await
            .starts_with(&format!("HTTP/1.1 {status}")));
    }
    let closed = send(addr, "/closed", "192.0.2.10").await;
    assert!(closed.starts_with("HTTP/1.1 503"));
    assert!(!closed.contains("called"));
    assert!(send(addr, "/open", "192.0.2.10").await.ends_with("called"));
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
}
