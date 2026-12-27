use axum::{
    body::{to_bytes, Body},
    extract::{Request, State},
    http::{Request as HttpRequest, StatusCode},
    middleware::{self, Next},
    response::{Html, Response},
    routing::get,
    Extension, Router,
};
use rf_feature_flags::{
    Feature, FeatureFlagError, FeatureFlagResult, FeatureFlags, FlagConfig, FlagScope, FlagStorage,
};
use serde_json::{json, Value};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tera::{Context, Tera};
use tower::ServiceExt;

const HTML: &str = r#"
{% set button = view_features["purchase-button"] %}
{% if button.active and button.value.color == "green" %}
    <button>{{ button.value.label }}</button>
{% else %}
    <p>Default purchase control</p>
{% endif %}
{% if view_features["counter"].active and view_features["counter"].value == 0 %}<p>Zero</p>{% endif %}
{% if view_features["null-variant"].active and view_features["null-variant"].present %}<p>Null variant</p>{% endif %}
{% if view_features["missing"].active or view_features["missing"].present %}<p>Unexpected missing state</p>{% endif %}
{% if view_features["internal-only"] is defined %}<p>Unexpected internal state</p>{% endif %}
"#;

#[derive(Clone, Copy)]
struct VerifiedUser(&'static str);

async fn page(Extension(user): Extension<VerifiedUser>) -> Result<Html<String>, StatusCode> {
    let snapshot = Feature::for_user(user.0)
        .view_snapshot(["purchase-button", "counter", "null-variant", "missing"])
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let mut context = Context::new();
    context
        .try_insert("view_features", &snapshot)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Tera::one_off(HTML, &context, true)
        .map(Html)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

async fn feature_scope(
    State(store): State<FeatureFlags>,
    request: Request,
    next: Next,
) -> Response {
    Feature::with_store(store, next.run(request)).await
}

fn app(store: FeatureFlags) -> Router {
    Router::new()
        // Model distinct server-verified identities. The handler never takes an
        // identity from a query parameter or uses arbitrary feature names.
        .route("/alice", get(page).layer(Extension(VerifiedUser("alice"))))
        .route("/bob", get(page).layer(Extension(VerifiedUser("bob"))))
        .layer(middleware::from_fn_with_state(store, feature_scope))
}

async fn request(app: Router, path: &str) -> (StatusCode, String) {
    let response = app
        .oneshot(
            HttpRequest::builder()
                .uri(path)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 16 * 1024).await.unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

#[tokio::test]
async fn http_renders_rich_features_for_two_verified_users() {
    let flags = FeatureFlags::new();
    let button = json!({"color": "green", "label": "<b>Try it</b>"});
    flags
        .set_value("purchase-button", FlagScope::User("alice"), button)
        .await
        .unwrap();
    flags
        .set_value("purchase-button", FlagScope::User("bob"), json!(false))
        .await
        .unwrap();
    flags
        .set_value("counter", FlagScope::Global, json!(0))
        .await
        .unwrap();
    flags
        .set_value("null-variant", FlagScope::User("alice"), Value::Null)
        .await
        .unwrap();
    flags
        .set_value("internal-only", FlagScope::Global, json!("private-value"))
        .await
        .unwrap();

    let router = app(flags);
    let ((alice_status, alice), (bob_status, bob)) =
        tokio::join!(request(router.clone(), "/alice"), request(router, "/bob"));
    assert_eq!(alice_status, StatusCode::OK);
    assert_eq!(bob_status, StatusCode::OK);
    assert!(
        alice.contains("<button>&lt;b&gt;Try it&lt;&#x2F;b&gt;</button>"),
        "{alice}"
    );
    assert!(!alice.contains("<b>Try it</b>"));
    assert!(alice.contains("<p>Null variant</p>"));
    assert!(bob.contains("<p>Default purchase control</p>"));
    assert!(!bob.contains("Try it") && !bob.contains("Null variant"));
    for body in [alice, bob] {
        assert!(body.contains("<p>Zero</p>"));
        assert!(!body.contains("Unexpected"));
        assert!(!body.contains("internal-only") && !body.contains("private-value"));
    }
}

#[derive(Default)]
struct RecordingStore {
    reads: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl FlagStorage for RecordingStore {
    async fn get(&self, name: &str) -> FeatureFlagResult<Option<FlagConfig>> {
        self.reads.lock().unwrap().push(name.to_owned());
        if name == "counter" {
            return Err(FeatureFlagError::StorageError(
                "sqlite test diagnostics".into(),
            ));
        }
        Ok(Some(FlagConfig::new(name).enable()))
    }

    async fn set(&self, _: FlagConfig) -> FeatureFlagResult<()> {
        unreachable!()
    }
    async fn delete(&self, _: &str) -> FeatureFlagResult<()> {
        unreachable!()
    }
    async fn list(&self) -> FeatureFlagResult<Vec<FlagConfig>> {
        unreachable!()
    }
}

#[tokio::test]
async fn allowlist_is_exact_and_an_error_never_renders_the_partial_snapshot() {
    let storage = Arc::new(RecordingStore::default());
    let flags = FeatureFlags::with_storage(storage.clone());
    let snapshot = flags
        .view_snapshot(
            FlagScope::User("alice"),
            ["purchase-button", "purchase-button"],
        )
        .await
        .unwrap();
    assert_eq!(&*storage.reads.lock().unwrap(), &["purchase-button"]);
    assert!(snapshot.get("purchase-button").unwrap().active);
    assert!(snapshot.get("internal-only").is_none());
    let serialized = serde_json::to_value(snapshot).unwrap();
    assert_eq!(
        serialized,
        json!({"purchase-button": {"active": true, "present": true, "value": true}})
    );

    let (status, body) =
        tokio::time::timeout(Duration::from_secs(3), request(app(flags), "/alice"))
            .await
            .unwrap();
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body.is_empty());
    assert_eq!(
        &*storage.reads.lock().unwrap(),
        &["purchase-button", "purchase-button", "counter"]
    );
    assert!(Feature::for_user("alice")
        .view_snapshot(["purchase-button"])
        .await
        .is_err());
}
