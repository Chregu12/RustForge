#![cfg(feature = "feature-flags")]

use axum::{extract::Extension, routing::get, Json, Router};
use rf::{features::FeatureFlags, prelude::Feature, Application, GlobalRouter};
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use tokio::{net::TcpListener, sync::Barrier};

#[derive(Clone)]
struct Account(String);

async fn experiment(
    Extension(account): Extension<Account>,
    Extension(barrier): Extension<Arc<Barrier>>,
) -> Json<Value> {
    barrier.wait().await;
    assert!(tokio::spawn(async { Feature::store().is_err() })
        .await
        .unwrap());
    let viewer = Feature::for_user(&account.0);
    Json(json!({
        "value": viewer.value("checkout").await.unwrap(),
        "active": viewer.active("checkout").await.unwrap(),
    }))
}

async fn exercise(left: FeatureFlags, right: FeatureFlags) {
    let barrier = Arc::new(Barrier::new(2));
    let mut tasks = Vec::new();
    let mut urls = Vec::new();
    for (store, variant, path) in [
        (left, json!({"button":"green"}), "/facade"),
        (right, Value::Bool(false), "/native"),
    ] {
        store
            .set_value("checkout", Feature::for_user("42"), variant)
            .await
            .unwrap();
        let routes = GlobalRouter::new();
        routes.add_get("/facade", experiment);
        let app = Application::from_routes(&routes)
            .with_feature_flags(store)
            .merge(Router::new().route("/native", get(experiment)))
            .into_router()
            .layer(Extension(Account("42".into())))
            .layer(Extension(barrier.clone()));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        urls.push(format!("http://{}{path}", listener.local_addr().unwrap()));
        tasks.push(tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap()
        }));
    }
    let client = rf_tls::http_client_builder()
        .unwrap()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let fetch = |index: usize| {
        let request = client.get(&urls[index]);
        async move {
            let body = request
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .bytes()
                .await
                .unwrap();
            serde_json::from_slice::<Value>(&body).unwrap()
        }
    };
    let (a, b) = tokio::join!(fetch(0), fetch(1));
    assert_eq!(a, json!({"value":{"button":"green"},"active":true}));
    assert_eq!(b, json!({"value":false,"active":false}));
    assert!(Feature::store().is_err());
    for task in tasks {
        task.abort();
        let _ = task.await;
    }
}

#[tokio::test]
async fn separate_applications_resolve_the_same_account_in_different_stores() {
    exercise(FeatureFlags::new(), FeatureFlags::new()).await;
}

#[cfg(feature = "feature-flags-sqlite")]
#[tokio::test]
async fn sqlite_namespaces_isolate_http_applications_using_one_database() {
    use rf::features::SqliteFlagStorage;
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let left = SqliteFlagStorage::new(pool.clone(), "left").await.unwrap();
    let right = SqliteFlagStorage::new(pool.clone(), "right").await.unwrap();
    exercise(
        FeatureFlags::with_storage(Arc::new(left)),
        FeatureFlags::with_storage(Arc::new(right)),
    )
    .await;
    pool.close().await;
}

mod discovery {
    use super::*;
    use axum::middleware;
    use rf::{
        features::{
            register_feature, resolver_trait, FeatureFlagResult, FeatureResolver, FlagScope,
        },
        web::{require_features, FeatureSubject},
    };

    #[derive(Default)]
    struct Preview;

    #[resolver_trait]
    impl FeatureResolver for Preview {
        fn name(&self) -> &'static str {
            "preview"
        }
        async fn resolve(&self, scope: FlagScope<'_>) -> FeatureFlagResult<Value> {
            Ok(json!(matches!(scope, FlagScope::Group("team"))))
        }
    }

    register_feature!(Preview);

    #[tokio::test]
    async fn discovered_flags_guard_real_routes_for_the_verified_subject() {
        fn gated() -> Router {
            Router::new()
                .route("/", get(|| async { "ran" }))
                .route_layer(middleware::from_fn(require_features([
                    "preview", "enabled",
                ])))
        }
        let flags = FeatureFlags::new().discover().unwrap();
        flags.enable("enabled").await.unwrap();
        let app = Application::from_router(
            Router::new()
                .nest(
                    "/team",
                    gated().layer(Extension(FeatureSubject::Group("team".into()))),
                )
                .nest(
                    "/user",
                    gated().layer(Extension(FeatureSubject::User("team".into()))),
                )
                .nest("/missing", gated()),
        )
        .with_feature_flags(flags.clone())
        .into_router();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = rf_tls::http_client_builder()
            .unwrap()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();
        let request = |name: &str| {
            client
                .get(format!("http://{addr}/{name}"))
                .header("x-user-id", "team")
                .send()
        };
        assert_eq!(request("missing").await.unwrap().status(), 401);
        assert_eq!(request("user").await.unwrap().status(), 403);
        assert_eq!(request("team").await.unwrap().text().await.unwrap(), "ran");
        flags.disable("enabled").await.unwrap();
        assert_eq!(request("team").await.unwrap().status(), 403);
        server.abort();
        let _ = server.await;
    }
}
