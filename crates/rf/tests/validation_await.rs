//! Manual validation works on request data or a standalone map.
#![deny(warnings)]

use rf::prelude::*;
use rf::web::axum::{
    body::{to_bytes, Body},
    http::Request,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use tower::ServiceExt;

fn signup_rules() -> ValidationRules {
    rules! { email: required | email }
}

struct Signup;

#[controller]
impl Signup {
    pub fn implicit() -> AppResult<impl IntoResponse> {
        let data = Validator::make(all(), signup_rules()).validate()?;
        Ok(json(data))
    }

    pub fn explicit() -> AppResult<impl IntoResponse> {
        let data = Validator::make(all(), signup_rules()).validate().await?;
        Ok(json(data))
    }
}

#[auto_await]
fn check(values: HashMap<String, Value>) -> AppResult<ValidatedData> {
    let mut validator = rf::facades::Validator::make(values, signup_rules());
    validator.messages(HashMap::from([("email.email", "Enter an email")]));
    Ok(validator.validate()?)
}

#[tokio::test]
async fn both_spellings_respond_with_only_checked_fields_or_422() {
    Route::post("/implicit", Signup::implicit);
    Route::post("/explicit", Signup::explicit);
    let app = rf::app();
    for path in ["/implicit", "/explicit"] {
        for (email, status) in [("ada@example.org", 200), ("invalid", 422)] {
            let payload = json!({"email":email, "admin":true});
            let request = Request::post(path)
                .header("Content-Type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap();
            let response = app.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), status);
            let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
            let body: Value = serde_json::from_slice(&bytes).unwrap();
            if status == 200 {
                assert_eq!(body, json!({"email":email}));
            } else {
                assert_eq!(body["errors"]["email"][0]["code"], "email");
            }
        }
    }
}

#[tokio::test]
async fn standalone_validation_preserves_custom_messages() {
    let values = HashMap::from([("email".into(), json!("invalid"))]);
    let Err(AppError::ValidationFailed { errors }) = check(values).await else {
        panic!("expected a validation error");
    };
    assert_eq!(errors["email"][0]["message"], "Enter an email");
    let input = HashMap::from([("email".into(), json!("visitor@example.org"))]);
    let checked = rf::Validator::make(input, signup_rules())
        .validate()
        .await
        .unwrap();
    assert_eq!(checked.get("email"), Some(&json!("visitor@example.org")));
}
