use axum::{body::Body, extract::FromRequest, http::Request};
use rf_macros::{form_request, validated};
use rf_validation::{
    form_request::__form_request_async_trait, FormRequest, FormRequestError, Rule, Validated,
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::atomic::{AtomicUsize, Ordering},
};

static EMAIL_CHECKS: AtomicUsize = AtomicUsize::new(0);

struct EmailCheck;

#[__form_request_async_trait]
impl Rule for EmailCheck {
    fn name(&self) -> &str {
        "email_check"
    }

    async fn validate(&self, value: &Value, _: &HashMap<String, Value>) -> Result<(), String> {
        EMAIL_CHECKS.fetch_add(1, Ordering::SeqCst);
        if value == "contact@example.com" {
            Ok(())
        } else {
            Err(self.message())
        }
    }

    fn message(&self) -> String {
        "Invalid fixture email".into()
    }
}

form_request! {
    struct Contact {
        #[validate(required, EmailCheck)]
        email: Option<String>,
        #[between(1, 5)]
        score: u8,
        read_only: bool,
    }

    fn authorize(&self) -> bool {
        !self.read_only
    }

    fn messages() -> HashMap<&'static str, &'static str> {
        HashMap::from([("email.required", "Contact email is required")])
    }

    fn prepare(&mut self) {
        self.email = self.email.take().map(|email| email.trim().to_owned());
    }
}

#[validated]
struct Rating {
    #[validate(required, between(2, 4))]
    score: Option<u8>,
}

fn body(data: Value) -> Request<Body> {
    Request::post("/")
        .header("Content-Type", "application/json")
        .body(Body::from(data.to_string()))
        .unwrap()
}

#[tokio::test]
async fn function_form_request_checks_prepared_rules_once_per_extraction() {
    let Validated(contact) = Validated::<Contact>::from_request(
        body(json!({"email": " contact@example.com ", "score": 3, "read_only": false})),
        &(),
    )
    .await
    .unwrap();
    assert_eq!(contact.email.as_deref(), Some("contact@example.com"));
    assert_eq!(EMAIL_CHECKS.load(Ordering::SeqCst), 1);

    assert!(matches!(
        Validated::<Contact>::from_request(
            body(json!({"email": "contact@example.com", "score": 3, "read_only": true})),
            &()
        )
        .await,
        Err(FormRequestError::Unauthorized)
    ));
    assert_eq!(EMAIL_CHECKS.load(Ordering::SeqCst), 1);

    let Err(FormRequestError::ValidationFailed(errors)) =
        Validated::<Contact>::from_request(body(json!({"score": 6, "read_only": false})), &())
            .await
    else {
        panic!("expected declared form errors");
    };
    assert_eq!(
        errors.get("email").unwrap()[0].message,
        "Contact email is required"
    );
    assert_eq!(errors.get("score").unwrap()[0].code, "between");
    assert_eq!(EMAIL_CHECKS.load(Ordering::SeqCst), 1);

    let direct = contact.validate().await.unwrap();
    assert_eq!(direct.score, 3);
    assert_eq!(EMAIL_CHECKS.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn attribute_form_request_preserves_errors_for_multi_argument_rules() {
    let Err(FormRequestError::ValidationFailed(errors)) =
        Validated::<Rating>::from_request(body(json!({"score": 1})), &()).await
    else {
        panic!("expected the range rule to reject the rating");
    };
    assert_eq!(errors.get("score").unwrap()[0].code, "between");

    let Err(FormRequestError::ValidationFailed(errors)) = (Rating { score: None }).validate().await
    else {
        panic!("expected a required rule error");
    };
    assert_eq!(errors.get("score").unwrap()[0].code, "required");

    let Validated(rating) = Validated::<Rating>::from_request(body(json!({"score": 3})), &())
        .await
        .unwrap();
    assert_eq!(rating.score, Some(3));
}
