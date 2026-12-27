#![cfg(feature = "derive")]

use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
    routing::post,
    Router,
};
use rf_validation::{Validate, ValidateDerive, ValidatedJson, ValidationErrors};
use serde::Deserialize;
use serde_json::{json, Value};
use tower::ServiceExt;

#[derive(Deserialize, ValidateDerive)]
struct Product {
    #[validate(required, message = "Name is required")]
    #[validate(between = [2, 4], alpha, message = "Use two to four letters")]
    name: String,
    #[validate(integer, positive)]
    units: i32,
    #[validate(digits_between = [3, 5])]
    postal: String,
}

#[derive(Deserialize, ValidateDerive)]
struct Order {
    deliver: bool,
    #[validate(required_if = ["deliver", "true"])]
    #[validate(nullable, email)]
    email: Option<String>,
    #[validate(required_with = "email", min = 2)]
    recipient: Option<String>,
    #[validate(required_unless = ["deliver", "true"])]
    pickup: Option<String>,
    #[validate]
    products: Vec<Product>,
}

async fn checkout(ValidatedJson(order): ValidatedJson<Order>) -> String {
    order.products.len().to_string()
}

async fn submit(payload: Value) -> (StatusCode, String) {
    let response = Router::new()
        .route("/orders", post(checkout))
        .oneshot(
            Request::post("/orders")
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 16 * 1024).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[tokio::test]
async fn validates_nested_rows_with_indexed_errors_and_unicode_lengths() {
    let product = json!({"name": "ÄÖÜ", "units": 1, "postal": "003"});
    let mut order = json!({
        "deliver": true, "email": "user@example.org", "recipient": "Mia",
        "products": [product, {"name": "a", "units": 0, "postal": "1secret23"}]
    });
    let (status, body) = submit(order.clone()).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(!body.contains("1secret23"));
    let data: Value = serde_json::from_str(&body).unwrap();
    let errors = &data["errors"];
    assert_eq!(errors.as_object().unwrap().len(), 3);
    assert_eq!(
        errors["products.1.name"][0]["message"],
        "Use two to four letters"
    );
    assert_eq!(errors["products.1.units"][0]["code"], "positive");
    assert_eq!(errors["products.1.postal"][0]["code"], "digits_between");
    order["products"].as_array_mut().unwrap().pop();
    assert_eq!(submit(order).await, (StatusCode::OK, "1".into()));
}

#[tokio::test]
async fn conditional_presence_is_checked_before_skipping_nulls() {
    let mut order = json!({"deliver": true, "products": []});
    for (field, code) in [
        ("email", "required_if"),
        ("recipient", "required_with"),
        ("pickup", "required_unless"),
    ] {
        let (status, body) = submit(order.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let data: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(data["errors"][field][0]["code"], code);
        order = match field {
            "email" => json!({"deliver": true, "email": "test@example.org", "products": []}),
            "recipient" => json!({"deliver": false, "email": null, "pickup": "  ", "products": []}),
            _ => json!({"deliver": false, "pickup": "Zurich", "products": []}),
        };
    }
    assert_eq!(submit(order).await, (StatusCode::OK, "0".into()));
}

#[derive(ValidateDerive)]
struct Details<'a> {
    #[validate(required, message = "A value is required")]
    #[validate(string, regex = "^[A-Z]+$", uppercase)]
    code: Option<&'a str>,
    #[validate(numeric, negative)]
    amount: String,
    #[validate(date, after = "2024-01-01", before = "2025-01-01", between_dates = ["2024-02-29", "2024-12-31"])]
    sent: &'a str,
    #[validate(date_format = "%d.%m.%Y")]
    due: &'a str,
    #[validate(digits = 3)]
    digits: String,
}

#[test]
fn optional_required_fields_dates_and_numeric_formats_are_checked() {
    let mut record = Details {
        code: Some("ABC"),
        amount: "-1.25".into(),
        sent: "2024-02-29",
        due: "31.12.2024",
        digits: "007".into(),
    };
    record.validate().unwrap();
    record.code = None;
    record.amount = "NaN".into();
    record.sent = "2023-02-29";
    record.due = "31.02.2024";
    record.digits = "00x7".into();
    let errors = ValidationErrors::from(record.validate().unwrap_err());
    for key in ["code", "amount", "sent", "due", "digits"] {
        assert!(errors.get(key).is_some(), "{key}");
    }
    assert_eq!(
        errors.get("code").unwrap()[0].message,
        "A value is required"
    );
    record.code = Some("   ");
    let errors = ValidationErrors::from(record.validate().unwrap_err());
    assert_eq!(errors.get("code").unwrap()[0].code, "required");
}

#[derive(ValidateDerive)]
struct Update {
    #[validate(exists = ["rf_derive_test_users", "id"])]
    id: i32,
    #[validate(unique_ignore = ["rf_derive_test_users", "email", "id"])]
    email: String,
}

#[test]
fn uniqueness_excludes_only_the_loaded_records_own_identifier() {
    rf_orm::DB::statement(
        "CREATE TEMPORARY TABLE rf_derive_test_users (id INTEGER PRIMARY KEY, email TEXT)",
    )
    .unwrap();
    rf_orm::DB::statement(
        "INSERT INTO rf_derive_test_users VALUES (1, 'a@example.org'), (2, 'b@example.org')",
    )
    .unwrap();
    let mut user = Update {
        id: 1,
        email: "a@example.org".into(),
    };
    user.validate().unwrap();
    user.email = "b@example.org".into();
    assert!(user
        .validate()
        .unwrap_err()
        .field_errors()
        .contains_key("email"));
    user.id = 3;
    assert!(user
        .validate()
        .unwrap_err()
        .field_errors()
        .contains_key("id"));
}

#[derive(ValidateDerive)]
struct Contact {
    #[validate(
        required,
        starts_with = "a",
        ends_with = "7",
        lowercase,
        alpha_numeric,
        max = 12
    )]
    login: String,
    #[validate(url)]
    website: String,
    #[validate(ip)]
    address: String,
    #[validate(uuid)]
    id: String,
    #[validate(min = 1, max = 50)]
    quota: u32,
    #[validate(numeric, between = [2, 10])]
    discount: String,
}

#[test]
fn validates_string_formats_and_numeric_sizes_on_typed_fields() {
    let mut input = Contact {
        login: "alex7".into(),
        website: "https://example.org/agenda".into(),
        address: "2001:db8::1".into(),
        id: "374416a5-81d9-48dd-8126-f4d50ad122d9".into(),
        quota: 2,
        discount: "3".into(),
    };
    input.validate().unwrap();
    input.login = "BAD".into();
    input.website = "invalid".into();
    input.address = "127.1.1.900".into();
    input.id = "123".into();
    input.quota = 0;
    input.discount = "12".into();
    let invalid = input.validate().unwrap_err();
    assert_eq!(invalid.field_errors().len(), 6);
    assert_eq!(invalid.field_errors()["login"].len(), 3);
    assert_eq!(invalid.field_errors()["quota"][0].code, "min");
    assert_eq!(invalid.field_errors()["discount"][0].code, "between");
}

#[derive(ValidateDerive)]
struct Envelope<T>
where
    T: Validate,
{
    #[validate(required, nested)]
    inner: Option<T>,
}

#[test]
fn generic_objects_preserve_nested_paths_and_missing_field_errors() {
    let mut envelope = Envelope::<Product> { inner: None };
    assert_eq!(
        envelope.validate().unwrap_err().field_errors()["inner"][0].code,
        "required"
    );
    envelope.inner = Some(Product {
        name: String::new(),
        units: 1,
        postal: "123".into(),
    });
    let errors = ValidationErrors::from(envelope.validate().unwrap_err());
    assert_eq!(
        errors.get("inner.name").unwrap()[0].message,
        "Name is required"
    );
}

#[test]
fn derived_database_rules_use_the_field_name_by_default_and_hide_internal_names() {
    #[derive(ValidateDerive)]
    struct Record {
        #[validate(exists = "rf_derive_test_records")]
        id: i32,
        #[validate(unique = "rf_derive_test_records")]
        name: String,
        #[validate(unique = ["rf_derive_test_records", "name", "id"])]
        original: String,
    }
    rf_orm::DB::statement(
        "CREATE TEMPORARY TABLE rf_derive_test_records (id INTEGER PRIMARY KEY, name TEXT)",
    )
    .unwrap();
    rf_orm::DB::statement("INSERT INTO rf_derive_test_records VALUES (11, 'A'), (12, 'B')")
        .unwrap();
    let mut record = Record {
        id: 11,
        name: "Z".into(),
        original: "A".into(),
    };
    record.validate().unwrap();
    record.name = "A".into();
    record.id = 123;
    let invalid = record.validate().unwrap_err();
    assert_eq!(invalid.field_errors().len(), 3);
    assert!(!invalid.to_string().contains("rf_derive_test_records"));
}
