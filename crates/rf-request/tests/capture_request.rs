use std::io;

use axum::{
    body::{to_bytes, Body, Bytes},
    extract::Path,
    http::{header::CONTENT_TYPE, Request, StatusCode},
    middleware::from_fn,
    routing::post,
    Json, Router,
};
use http_body_util::{BodyExt, Full, Limited};
use rf_request::{capture_request, input};
use serde_json::{json, Value};
use tower::ServiceExt;

#[tokio::test]
async fn capture_request_preserves_unparsed_payload_and_route_context() {
    const PAYLOAD: &[u8] = b"\x00\x01\xffraw payload";

    let app = Router::new()
        .route(
            "/upload/{key}",
            post(|Path(key): Path<String>, bytes: Bytes| async move {
                assert_eq!(key, "artifact");
                assert_eq!(input::<bool>("overwrite"), Some(true));
                bytes
            }),
        )
        .layer(from_fn(capture_request));

    for media_type in ["application/octet-stream", "application/json-seq"] {
        let request = Request::post("/upload/artifact?overwrite=true")
            .header(CONTENT_TYPE, media_type)
            .body(Body::from(PAYLOAD))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(to_bytes(response.into_body(), 1024).await.unwrap(), PAYLOAD);
    }
}

#[tokio::test]
async fn capture_request_exposes_json_to_globals_and_the_handler_extractor() {
    let app = Router::new()
        .route(
            "/",
            post(|Json(body): Json<Value>| async move {
                assert_eq!(input::<String>("name").as_deref(), Some("body"));
                Json(body)
            }),
        )
        .layer(from_fn(capture_request));

    let request = Request::post("/?name=query")
        .header(CONTENT_TYPE, "Application/JSON; charset=utf-8")
        .body(Body::from(r#"{"name":"body"}"#))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 1024).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"name": "body"})
    );
}

#[tokio::test]
async fn capture_request_rejects_malformed_oversized_and_unreadable_bodies() {
    async fn unreachable_handler() -> StatusCode {
        panic!("invalid body reached the handler");
    }

    let app = Router::new()
        .route("/", post(unreachable_handler))
        .layer(from_fn(capture_request));

    let read_error = Full::new(Bytes::from_static(b"{}"))
        .map_err(|never| match never {})
        .with_trailers(async { Some(Err(io::Error::other("private transport error"))) });

    for (media_type, body, status) in [
        ("application/json", Body::from("{"), StatusCode::BAD_REQUEST),
        (
            "application/json",
            Body::new(read_error),
            StatusCode::BAD_REQUEST,
        ),
        (
            "application/json",
            Body::from(vec![b' '; 10 * 1024 * 1024 + 1]),
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
        (
            "application/json",
            Body::new(Limited::new(Body::from("{}"), 1)),
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
        (
            "multipart/form-data; boundary=example",
            Body::new(Limited::new(Body::from("--example--\r\n"), 1)),
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
    ] {
        let request = Request::post("/")
            .header(CONTENT_TYPE, media_type)
            .body(body)
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();

        assert_eq!(response.status(), status);
        assert_eq!(response.headers()[CONTENT_TYPE], "application/json");
        let body = to_bytes(response.into_body(), 1024).await.unwrap();
        let expected = if status == StatusCode::BAD_REQUEST {
            json!({
                "error": "Invalid request body",
                "message": "The request body could not be parsed.",
            })
        } else {
            json!({
                "error": "Payload too large",
                "message": "The request body exceeds the allowed size limit.",
            })
        };
        assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), expected);
    }
}
