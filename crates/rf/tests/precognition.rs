use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

use axum::{
    body::{to_bytes, Body},
    extract::DefaultBodyLimit,
    http::{header::VARY, Method, Request, StatusCode},
    middleware::from_fn,
    response::Response,
    routing::post,
    Extension, Json, Router,
};
use rf::prelude::{rules, Precognition};
use rf_auth::{require_auth_with, Claims, JwtManager};
use rf_validation::{ValidatedData, ValidationRules};
use serde_json::{json, Value};
use tower::ServiceExt;

const VALID: &str =
    r#"{"email":"user@example.com","confirm":"user@example.com","name":"Taylor","admin":true}"#;

fn registration_rules() -> ValidationRules {
    rules! {
        email: required | email,
        confirm: required | same("email"),
        name: required | string,
    }
}

fn app(writes: Arc<AtomicUsize>) -> Router {
    let handler = move |Extension(values): Extension<ValidatedData>| {
        writes.fetch_add(1, Ordering::SeqCst);
        async move { (StatusCode::CREATED, [(VARY, "Origin")], Json(values)) }
    };
    Router::new()
        .route(
            "/users",
            post(handler)
                .route_layer(from_fn(Precognition::json(registration_rules)))
                .route_layer(DefaultBodyLimit::max(256)),
        )
        .route("/other", post(|| async { StatusCode::CREATED }))
}

fn request(body: &str, preview: Option<&str>, only: Option<&str>) -> Request<Body> {
    let mut request = Request::post("/users").header("Content-Type", "application/json");
    if let Some(preview) = preview {
        request = request.header("Precognition", preview);
    }
    if let Some(only) = only {
        request = request.header("Precognition-Validate-Only", only);
    }
    request.body(Body::from(body.to_owned())).unwrap()
}

async fn body_json(response: Response) -> Value {
    let body = to_bytes(response.into_body(), 16384).await.unwrap();
    serde_json::from_slice(&body).unwrap()
}

#[tokio::test]
async fn preview_validates_without_writing_and_submit_uses_checked_fields() {
    let writes = Arc::new(AtomicUsize::new(0));
    let app = app(Arc::clone(&writes));

    let response = app
        .clone()
        .oneshot(request(VALID, Some("true"), None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(response.headers()["precognition"], "true");
    assert_eq!(response.headers()["precognition-success"], "true");
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert_eq!(response.headers()[VARY], "Precognition");
    assert!(to_bytes(response.into_body(), 0).await.unwrap().is_empty());
    assert_eq!(writes.load(Ordering::SeqCst), 0);

    let response = app.oneshot(request(VALID, None, None)).await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    assert!(!response.headers().contains_key("precognition"));
    assert!(!response.headers().contains_key("precognition-success"));
    let vary = response.headers().get_all(VARY).iter().collect::<Vec<_>>();
    assert_eq!(vary, ["Origin", "Precognition"]);
    assert_eq!(
        body_json(response).await,
        json!({
            "email": "user@example.com",
            "confirm": "user@example.com",
            "name": "Taylor",
        })
    );
    assert_eq!(writes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn field_selection_only_applies_to_previews_and_preserves_cross_field_inputs() {
    let writes = Arc::new(AtomicUsize::new(0));
    let app = app(Arc::clone(&writes));
    let fields = r#"{"email":"not-an-email","confirm":"not-an-email"}"#;

    let response = app
        .clone()
        .oneshot(request(fields, Some("true"), Some(" confirm,confirm ")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);

    let mismatch = r#"{"email":"user@example.com","confirm":"another@example.com"}"#;
    let response = app
        .clone()
        .oneshot(request(mismatch, Some("true"), Some("confirm")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(response.headers()["precognition"], "true");
    assert!(!response.headers().contains_key("precognition-success"));
    let errors = body_json(response).await;
    assert_eq!(errors["errors"].as_object().unwrap().len(), 1);
    assert_eq!(errors["errors"]["confirm"][0]["code"], "same");

    let response = app
        .oneshot(request(fields, Some("false"), Some("confirm")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(!response.headers().contains_key("precognition"));
    let errors = body_json(response).await;
    assert_eq!(errors["errors"]["email"][0]["code"], "email");
    assert_eq!(errors["errors"]["name"][0]["code"], "required");
    assert_eq!(writes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn bad_bodies_and_header_values_cannot_reach_the_handler() {
    let writes = Arc::new(AtomicUsize::new(0));
    let app = app(Arc::clone(&writes));
    let mut wrong_type = request(VALID, Some("true"), None);
    wrong_type
        .headers_mut()
        .insert("Content-Type", "text/plain".parse().unwrap());

    for (request, expected) in [
        (request("{", Some("true"), None), StatusCode::BAD_REQUEST),
        (request("[]", Some("true"), None), StatusCode::BAD_REQUEST),
        (
            request(VALID, Some("true"), Some("name,")),
            StatusCode::BAD_REQUEST,
        ),
        (
            request(VALID, Some("true"), Some("unknown")),
            StatusCode::BAD_REQUEST,
        ),
        (
            request(&" ".repeat(257), Some("true"), None),
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
        (wrong_type, StatusCode::UNSUPPORTED_MEDIA_TYPE),
    ] {
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), expected);
        assert_eq!(response.headers()["precognition"], "true");
        assert!(!response.headers().contains_key("precognition-success"));
    }

    let mut duplicate = request(VALID, Some("false"), None);
    duplicate
        .headers_mut()
        .append("Precognition", "true".parse().unwrap());
    for malformed in [duplicate, request(VALID, Some("maybe"), None)] {
        let response = app.clone().oneshot(malformed).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!response.headers().contains_key("precognition-success"));
    }
    assert_eq!(writes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn preview_is_enabled_only_on_the_configured_endpoint() {
    let writes = Arc::new(AtomicUsize::new(0));
    let app = app(Arc::clone(&writes));
    let mut other = request(VALID, Some("true"), None);
    *other.uri_mut() = "/other".parse().unwrap();
    let response = app.clone().oneshot(other).await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    assert!(!response.headers().contains_key("precognition"));

    let mut wrong_method = request(VALID, Some("true"), None);
    *wrong_method.method_mut() = Method::GET;
    let response = app.oneshot(wrong_method).await.unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert!(!response.headers().contains_key("precognition"));
    assert_eq!(writes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn jwt_authentication_runs_before_body_validation_for_both_modes() {
    let writes = Arc::new(AtomicUsize::new(0));
    let jwt = Arc::new(JwtManager::new("precognition-test-secret-at-least-32-bytes").unwrap());
    let claims = Claims::new(7, "user@example.com".into(), vec![], 1);
    let token = jwt.generate_token(&claims).unwrap();
    let app = app(Arc::clone(&writes)).route_layer(from_fn(require_auth_with(jwt)));

    for preview in [None, Some("true")] {
        let response = app
            .clone()
            .oneshot(request("{", preview, None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(!response.headers().contains_key("precognition-success"));
    }

    let mut signed = request(VALID, Some("true"), None);
    signed
        .headers_mut()
        .insert("Authorization", format!("Bearer {token}").parse().unwrap());
    let response = app.oneshot(signed).await.unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(response.headers()["precognition-success"], "true");
    assert_eq!(writes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn route_facade_works_with_rf_request_capture() {
    let writes = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&writes);
    rf::Route::post("/users", move |data: ValidatedData| {
        count.fetch_add(1, Ordering::SeqCst);
        async move { (StatusCode::CREATED, Json(data)) }
    })
    .middleware(Precognition::json(registration_rules));
    let app = rf::app();

    let response = app
        .clone()
        .oneshot(request(VALID, Some("true"), None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(response.headers()["precognition-success"], "true");
    assert_eq!(writes.load(Ordering::SeqCst), 0);

    let response = app
        .clone()
        .oneshot(request("{", Some("true"), None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(!response.headers().contains_key("precognition"));
    assert_eq!(writes.load(Ordering::SeqCst), 0);

    let response = app.oneshot(request(VALID, None, None)).await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    assert!(body_json(response).await.get("admin").is_none());
    assert_eq!(writes.load(Ordering::SeqCst), 1);
}
