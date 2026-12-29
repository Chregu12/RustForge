use axum::{routing::get, Router};
use rf_view::{View, ViewFacade};
use serde_json::json;
use std::{collections::HashMap, net::SocketAddr, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

async fn fetch(addr: SocketAddr, path: &str) -> String {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let request =
            format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut reply = String::new();
        stream.read_to_string(&mut reply).await.unwrap();
        reply
    })
    .await
    .expect("view request timed out")
}

#[tokio::test(flavor = "current_thread")]
async fn facade_and_layout_render_escaped_html_and_redact_missing_views() {
    ViewFacade::init_from_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/views")).unwrap();
    let app = Router::new()
        .route(
            "/facade",
            get(|| async {
                ViewFacade::make("pages.greeting", HashMap::new())
                    .with_data("title", json!("<i>A & B</i>"))
            }),
        )
        .route(
            "/layout",
            get(|| async {
                View::make("pages.greeting", json!({"title":"<script>"})).layout("layouts.base")
            }),
        )
        .route(
            "/missing",
            get(|| async { ViewFacade::make("private.directory.missing", HashMap::new()) }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let response = fetch(addr, "/facade").await;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.contains("content-type: text/html"));
    assert!(response.contains("&lt;i&gt;A &amp; B&lt;"));
    assert!(!response.contains("<i>"));
    let layout = fetch(addr, "/layout").await;
    assert!(
        layout.ends_with("<main><h1>&lt;script&gt;</h1></main>"),
        "{layout}"
    );
    let missing = fetch(addr, "/missing").await;
    assert!(missing.starts_with("HTTP/1.1 500"), "{missing}");
    assert!(missing.ends_with("<h1>500 Internal Server Error</h1>"));
    assert!(!missing.contains("private") && !missing.contains(".tera"));
    server.abort();
    let _ = server.await;
}
