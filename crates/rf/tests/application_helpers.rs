#![cfg(feature = "helpers")]
use axum::{body::Body, http::Request, middleware, response::IntoResponse, routing::get, Router};
use rf::{
    background::queue::{async_trait, Job, QueueError},
    helpers as h, Cache, Config, Context, Jobs, Session,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::HashMap,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};
use tower::ServiceExt;

#[test]
fn hashes_reject_truncation_and_registered_policies_require_the_right_actor() {
    use rf_auth::authorization::{
        policies::post_policy::{Post, PostPolicy, User},
        PolicyRegistry,
    };
    let password = "parity-test-only";
    let hashed = h::bcrypt(password).unwrap();
    assert!(rf_auth::PasswordHasher::bcrypt(12)
        .unwrap()
        .verify(password, &hashed)
        .unwrap());
    assert!(h::bcrypt(&"ß".repeat(37)).is_err());
    let mut policies = PolicyRegistry::new();
    assert!(h::policy::<User, Post>(&policies).is_none());
    policies.register::<User, Post, _>(PostPolicy);
    assert!(h::policy::<User, Post>(&policies).is_some());
    assert!(h::policy::<(), Post>(&policies).is_none());
    let ring = h::KeyRing::new(&h::Encryptor::generate_key(), &[]).unwrap();
    let envelope = h::encrypt("private", &ring).unwrap();
    assert_eq!(h::decrypt(&envelope, &ring).unwrap(), "private");
}

#[tokio::test]
async fn scoped_request_context_auth_and_session_helpers_do_not_cross_requests() {
    async fn page() -> impl IntoResponse {
        let user = h::request(|ctx| ctx.fields["login"].as_str().unwrap().to_owned());
        assert!(h::session("login").is_none());
        Session::put("login", json!(user));
        let scoped = h::session("login").unwrap();
        assert!(h::auth(None).guest());
        assert!(h::auth(Some("api")).guest());
        let cookie = h::cookie("__Host-check", &user).unwrap();
        h::response(202)
            .header("set-cookie", cookie.to_string())
            .json(&scoped)
            .build()
    }

    let app = Router::new()
        .route("/me", get(page))
        .layer(middleware::from_fn(rf_request::capture_request))
        .layer(middleware::from_fn(rf::session_scope));
    let visit = |name: &'static str| {
        let router = app.clone();
        async move {
            let request = Request::builder()
                .uri(format!("/me?login={name}"))
                .body(Body::empty())
                .unwrap();
            let response = rf_auth::with_auth_scope(router.oneshot(request))
                .await
                .unwrap();
            assert_eq!(response.status(), 202);
            assert!(response.headers().get_all("set-cookie").iter().any(|v| v
                .to_str()
                .unwrap()
                .starts_with(&format!("__Host-check={name};"))));
            let body = axum::body::to_bytes(response.into_body(), 1024)
                .await
                .unwrap();
            assert_eq!(serde_json::from_slice::<String>(&body).unwrap(), name);
        }
    };
    tokio::join!(visit("alice"), visit("bob"));
    assert!(!rf::in_session_scope());
    assert!(!rf_auth::in_auth_scope());
}

#[cfg(feature = "providers")]
#[tokio::test]
async fn container_resolution_obeys_scope_boundaries() {
    let root = rf::providers::Container::new();
    root.singleton_type(|| 7u32).await;
    assert!(h::app().is_none());
    rf::App::scope(&root, async {
        assert!(h::app().is_some());
        assert_eq!(*h::resolve::<u32>().await.unwrap(), 7);
        assert!(h::resolve::<String>().await.is_err());
    })
    .await;
    assert!(h::resolve::<u32>().await.is_err());
}

#[tokio::test]
async fn fields_validation_logging_dates_and_view_errors_use_the_real_facades() {
    Config::set_value("helpers.test", json!(85));
    assert_eq!(h::config::<u32>("helpers.test"), Some(85));
    assert!(h::config::<Vec<u32>>("helpers.test").is_none());
    assert!(h::env("RUSTFORGE_HELPER_TEST_UNDEFINED_38B7D9").is_none());
    Cache::put("helper-check", 7, Duration::from_secs(30)).unwrap();
    assert_eq!(h::cache::<i32>("helper-check").unwrap(), Some(7));
    Context::scope(async {
        Context::add("visible", "ready").unwrap();
        Context::add_hidden("hidden", "secret").unwrap();
        assert_eq!(h::context("visible"), Some(json!("ready")));
        assert_eq!(h::context("hidden"), None);
        h::info("helper context test");
        let _record = h::logger("stderr").field("count", 3);
    })
    .await;
    let before = h::now().to_zoned(jiff::tz::TimeZone::UTC).date();
    let today = h::today();
    assert!((before..=h::now().to_zoned(jiff::tz::TimeZone::UTC).date()).contains(&today));

    let mut validator = h::validator(HashMap::new());
    let rule: Box<dyn rf_validation::Rule> = Box::new(rf_validation::rules::string::RequiredRule);
    validator.rules(HashMap::from([("name", vec![rule])]));
    assert!(validator.validate().await.is_err());
    assert!(h::view("missing.test.view", HashMap::new()).is_err());
}

#[derive(Serialize, Deserialize)]
struct Notice;
static HANDLED: AtomicUsize = AtomicUsize::new(0);
#[async_trait::async_trait]
impl Job for Notice {
    async fn handle(&self) -> Result<(), QueueError> {
        HANDLED.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    fn job_type(&self) -> &'static str {
        "helpers.notice"
    }
}

#[tokio::test]
async fn queued_and_inline_jobs_are_distinct_and_conditional_broadcasts_short_circuit() {
    let fake = Jobs::fake();
    fake.scope(async {
        assert!(!h::dispatch(Notice).unwrap().is_empty());
        assert_eq!(HANDLED.load(Ordering::SeqCst), 0);
        h::dispatch_sync(Notice).await.unwrap();
        fake.assert_pushed_count::<Notice>(1);
    })
    .await;
    assert_eq!(HANDLED.load(Ordering::SeqCst), 1);
    let channel = rf_broadcast::Channel::public("helpers");
    let event = rf_broadcast::SimpleEvent::new("update", json!(1), vec![channel.clone()]);
    assert!(!h::broadcast_if(false, &channel, &event).unwrap());
    assert!(!h::broadcast_unless(true, &channel, &event).unwrap());
    assert!(h::broadcast_if(true, &channel, &event).unwrap());
    assert!(h::broadcast_unless(false, &channel, &event).unwrap());
}
