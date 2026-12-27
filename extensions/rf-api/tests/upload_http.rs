mod common;

use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use common::{HttpTestApp, MANAGEMENT_TOKEN};
use serde_json::Value;
use tower::ServiceExt;
use uuid::Uuid;

fn file_part(filename: &str, mime: &str, contents: &str) -> String {
    format!("--rustforge\r\nContent-Disposition: form-data; name=\"document\"; filename=\"{filename}\"\r\nContent-Type: {mime}\r\n\r\n{contents}\r\n")
}

fn metadata() -> &'static str {
    "--rustforge\r\nContent-Disposition: form-data; name=\"caption\"\r\n\r\nSome text\r\n"
}

async fn upload(app: &HttpTestApp, body: &str) -> (StatusCode, Value) {
    let request = Request::post("/upload")
        .header("authorization", format!("Bearer {MANAGEMENT_TOKEN}"))
        .header("content-type", "multipart/form-data; boundary=rustforge")
        .body(Body::from(format!("{body}--rustforge--\r\n")))
        .unwrap();
    let response = app.router().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 16 * 1024).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn ignores_metadata_and_never_uses_the_client_name_for_storage() {
    let app = HttpTestApp::new();
    let upload_body = format!(
        "{}{}",
        metadata(),
        file_part("../same.html", "text/plain; charset=utf-8", "Grün")
    );
    let mut paths = Vec::new();
    for _ in 0..2 {
        let (status, body) = upload(&app, &upload_body).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let data = &body["data"];
        let key = data["path"].as_str().unwrap();
        Uuid::parse_str(key.strip_suffix(".txt").unwrap()).unwrap();
        assert_eq!(data["size"], 5);
        assert_eq!(data["mime_type"], "text/plain");
        assert_eq!(data["url"], format!("/storage/public/{key}"));
        let stored = app.public_storage_path().join(key);
        assert_eq!(std::fs::read_to_string(&stored).unwrap(), "Grün");
        paths.push(stored);
    }
    assert_ne!(paths[0], paths[1]);
    assert!(!app
        .public_storage_path()
        .parent()
        .unwrap()
        .join("same.html")
        .exists());
}

#[tokio::test]
async fn invalid_uploads_leave_the_public_disk_empty() {
    let app = HttpTestApp::new();
    for part in [
        metadata().to_string(),
        file_part("", "text/plain", "empty filename"),
        file_part("fake.png", "image/png", "plain text"),
        file_part("fake.doc", "application/msword", "plain text"),
        file_part("page.html", "text/html", "text"),
        file_part("text.txt", "text/plain", "<ScRiPt>"),
        file_part("binary.txt", "text/plain", "a\0b"),
    ] {
        let (status, body) = upload(&app, &part).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
    assert_eq!(
        std::fs::read_dir(app.public_storage_path())
            .unwrap()
            .count(),
        0
    );
}

#[tokio::test]
async fn respects_router_body_limit() {
    let app = HttpTestApp::with_server(|server| {
        server
            .with_management_token(MANAGEMENT_TOKEN)
            .unwrap()
            .with_max_body_size(200)
    });
    let (status, body) = upload(&app, &file_part("x", "text/plain", &"x".repeat(2048))).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{body}");
    assert_eq!(
        std::fs::read_dir(app.public_storage_path())
            .unwrap()
            .count(),
        0
    );
}

#[tokio::test]
async fn a_broken_disk_does_not_expose_internal_storage_details() {
    let app = HttpTestApp::new();
    let root = app.public_storage_path();
    std::fs::remove_dir(&root).unwrap();
    std::fs::write(&root, "obstruction").unwrap();
    let (status, body) = upload(&app, &file_part("x.txt", "text/plain", "hello")).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["code"], "STORE_FAILED");
    assert!(body.get("errors").is_none());
    assert!(!body.to_string().contains(root.to_str().unwrap()));
}

#[tokio::test]
async fn management_endpoints_are_opt_in_and_require_one_valid_token() {
    let default = HttpTestApp::with_server(|server| {
        assert!(server.clone().with_management_token("").is_err());
        assert!(server.clone().with_management_token("too-short").is_err());
        server
    });
    let protected = HttpTestApp::new();
    for app in [&default, &protected] {
        let response = app
            .router()
            .oneshot(Request::get("/health").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
    for (method, path) in [
        ("GET", "/commands"),
        ("POST", "/invoke"),
        ("POST", "/upload"),
    ] {
        let request = || Request::builder().method(method).uri(path);
        let response = default
            .router()
            .oneshot(request().body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        for headers in [
            vec![],
            vec!["Bearer wrong".to_owned()],
            vec![
                format!("Bearer {MANAGEMENT_TOKEN}"),
                "Bearer other".to_owned(),
            ],
        ] {
            let mut req = request();
            for header in headers {
                req = req.header("authorization", header);
            }
            let response = protected
                .router()
                .oneshot(req.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
            assert_eq!(response.headers()["www-authenticate"], "Bearer");
        }
    }
    let response = protected
        .router()
        .oneshot(
            Request::get("/commands")
                .header("authorization", format!("bearer {MANAGEMENT_TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["cache-control"], "private, no-store");
    let response = protected
        .router()
        .oneshot(
            Request::post("/invoke")
                .header("authorization", format!("Bearer {MANAGEMENT_TOKEN}"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"command":"list","format":"json"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}
