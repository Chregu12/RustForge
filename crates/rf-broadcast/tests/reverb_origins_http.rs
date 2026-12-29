#![cfg(feature = "pusher")]

use axum::{response::Html, routing::get, Router};
use rf_broadcast::reverb::{reverb_router, ReverbApp, ReverbConfig};
use std::{net::SocketAddr, path::PathBuf, process::Command, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};

fn app(id: &str, policy: &[&str]) -> ReverbApp {
    let mut config = ReverbConfig::new(id, id, "fixture-signing-key");
    config.allowed_origins = policy.iter().map(ToString::to_string).collect();
    ReverbApp::new(config).unwrap()
}

async fn upgrade(addr: SocketAddr, key: &str, origin_headers: &str) -> u16 {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let nonce = tokio_tungstenite::tungstenite::handshake::client::generate_key();
    let request = format!(
        "GET /app/{key}?protocol=7 HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {nonce}\r\n{origin_headers}\r\n",
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut status = String::new();
    tokio::time::timeout(
        Duration::from_secs(5),
        BufReader::new(stream).read_line(&mut status),
    )
    .await
    .unwrap()
    .unwrap();
    status.split_whitespace().nth(1).unwrap().parse().unwrap()
}

#[tokio::test]
async fn websocket_upgrade_checks_exact_and_host_policies_over_tcp() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let local = format!("http://{addr}");
    let router = reverb_router([
        app("host", &["app.fixture.test"]),
        app("exact", &["https://app.fixture.test:9000/", local.as_str()]),
        app("wildcard", &["*"]),
    ])
    .unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    for (app, origin, status) in [
        ("host", "https://app.fixture.test", 101),
        ("host", "https://app.fixture.test:9443", 101),
        ("host", "https://sub.app.fixture.test", 403),
        ("host", "http://app.fixture.test", 403),
        ("exact", "https://app.fixture.test:9000", 101),
        ("exact", "https://app.fixture.test", 403),
        ("exact", local.as_str(), 101),
        ("wildcard", "https://separate.fixture.test", 101),
        ("wildcard", local.as_str(), 403),
        ("wildcard", "null", 403),
        ("wildcard", "https://app.fixture.test/path", 403),
    ] {
        assert_eq!(
            upgrade(addr, app, &format!("Origin: {origin}\r\n")).await,
            status,
            "{app} {origin}"
        );
    }
    assert_eq!(
        upgrade(
            addr,
            "wildcard",
            "Origin: https://app.fixture.test\r\nOrigin: https://other.fixture.test\r\n"
        )
        .await,
        403
    );
    assert_eq!(upgrade(addr, "host", "").await, 101);
    server.abort();
}

#[test]
fn invalid_allowlist_entries_fail_at_registration() {
    for entry in [
        "null",
        "https://user@app.fixture.test",
        "app.fixture.test/path",
        "http://app.fixture.test",
        "*.fixture.test",
    ] {
        let mut config = ReverbConfig::new("fixture", "key", "secret");
        config.allowed_origins.push(entry.into());
        assert!(ReverbApp::new(config).is_err(), "{entry}");
    }
}

#[tokio::test]
#[ignore = "requires Python and Playwright Chrome/WebKit"]
async fn native_browser_websocket_handshake_respects_reverb_origin_policy() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let origin = format!("http://{addr}");
    let router = Router::new()
        .merge(reverb_router([app("allowed", &[&origin]), app("blocked", &["other.fixture.test"])]).unwrap())
        .route("/", get(|| async {
            Html(r#"<!doctype html><meta charset="utf-8"><output id="result">pending</output><script type="module" src="/origin.mjs"></script>"#)
        }))
        .route("/origin.mjs", get(|| async {
            ([("content-type", "text/javascript")], include_str!("fixtures/reverb_origin_browser.mjs"))
        }));
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let python = std::env::var_os("RF_REACTIVE_PYTHON").unwrap_or_else(|| {
        if cfg!(windows) {
            "python".into()
        } else {
            "python3".into()
        }
    });
    let result = tokio::time::timeout(
        Duration::from_secs(60),
        tokio::task::spawn_blocking(move || {
            Command::new(python)
                .arg(manifest.join("../rf-view/tests/fixtures/reactive_browser.py"))
                .arg("")
                .arg(origin)
                .output()
        }),
    )
    .await
    .unwrap()
    .unwrap()
    .unwrap();
    server.abort();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}
