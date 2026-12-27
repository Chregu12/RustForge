#![deny(warnings)]

use rf::prelude::*;
use rf::web::axum::{
    body::{to_bytes, Body},
    http::Request,
};
use tower::ServiceExt;

#[derive(serde::Deserialize, Validate)]
#[serde(crate = "serde")]
struct Contact {
    #[validate(email, message = "Check your email")]
    #[validate(min = 5)]
    email: String,
}

#[derive(serde::Deserialize, Validate)]
#[serde(crate = "serde")]
struct Profile {
    #[validate]
    owner: Contact,
    #[validate]
    contacts: Vec<Contact>,
    newsletter: bool,
    #[validate(required_if = ["newsletter", "true"], date)]
    start: Option<String>,
}

async fn update(ValidatedJson(profile): ValidatedJson<Profile>) -> impl IntoResponse {
    json(profile.owner.email)
}

#[tokio::test]
async fn checked_fields_never_fall_back_to_an_unvalidated_body() {
    use rf::web::axum::{routing::post, Router};
    let app = Router::new().route("/", post(|data: ValidatedData| async move { json(data) }));
    let req = Request::post("/")
        .header("Content-Type", "application/json")
        .body(Body::from(r#"{"unvalidated":true}"#))
        .unwrap();
    let response = app.oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn typed_input_preserves_multiple_and_nested_errors_over_http() {
    Route::post("/profile", update);
    let app = rf::app();
    let send = |body: serde_json::Value| {
        app.clone().oneshot(
            Request::post("/profile")
                .header("Content-Type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
    };
    let valid = serde_json::json!({
        "owner": {"email": "owner@example.org"},
        "contacts": [{"email": "a@example.org"}, {"email": "b@example.org"}],
        "newsletter": true,
        "start": "2026-03-01"
    });
    let profile: Profile = serde_json::from_value(valid.clone()).unwrap();
    profile.validate().unwrap();
    assert_eq!(send(valid.clone()).await.unwrap().status(), 200);

    let mut invalid_day = valid.clone();
    invalid_day["start"] = "2026-02-29".into();
    let response = send(invalid_day).await.unwrap();
    assert_eq!(response.status(), 422);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let errors: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(errors["errors"]["start"][0]["code"], "date");

    let mut invalid = valid;
    invalid["owner"]["email"] = "bad".into();
    invalid["contacts"][1]["email"] = "no-at-sign".into();
    invalid["start"] = serde_json::Value::Null;
    let response = send(invalid).await.unwrap();
    assert_eq!(response.status(), 422);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let problem: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let fields = &problem["errors"];
    assert_eq!(fields.as_object().unwrap().len(), 3);
    assert_eq!(fields["owner.email"][0]["message"], "Check your email");
    assert_eq!(fields["owner.email"][1]["code"], "min");
    assert_eq!(fields["contacts.1.email"][0]["code"], "email");
    assert_eq!(fields["start"][0]["code"], "required_if");
}

#[tokio::test]
async fn typed_body_distinguishes_wrong_content_type_size_and_malformed_data() {
    use rf::web::axum::{extract::DefaultBodyLimit, routing::post, Router};
    let app = Router::new()
        .route("/", post(update))
        .layer(DefaultBodyLimit::max(64));
    for (content_type, payload, expected) in [
        ("text/plain", "{}".to_string(), 415),
        ("application/json", "x".repeat(65), 413),
        ("application/json", "{".to_string(), 400),
        (
            "application/json",
            r#"{"owner":"raw-input"}"#.to_string(),
            400,
        ),
    ] {
        let request = Request::post("/")
            .header("Content-Type", content_type)
            .body(Body::from(payload))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), expected);
        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        let body = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(!body.contains("raw-input"));
    }
}
