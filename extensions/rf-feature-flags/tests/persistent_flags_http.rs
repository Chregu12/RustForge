#![cfg(any(feature = "storage-sqlite", feature = "storage-postgres"))]

use axum::{
    body::{to_bytes, Body},
    extract::{Path, State},
    http::{header, Method, Request, StatusCode},
    response::Response,
    routing::{get, put},
    Json, Router,
};
use rf_feature_flags::{FeatureFlagError, FeatureFlags, FlagConfig, FlagStorage};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt;

const FLAG: &str = "onboarding";
const NAMESPACE: &str = "test-application";

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Change {
    Users(Vec<String>),
    Groups(Vec<String>),
    Percentage(f64),
}

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
struct Evaluation {
    user: bool,
    rollout: bool,
    group: bool,
}

fn app(flags: Arc<FeatureFlags>) -> Router {
    Router::new()
        .route("/flags/{flag}", put(update).delete(delete))
        .route("/flags/{flag}/{user}/{group}", get(evaluate))
        .with_state(flags)
}

fn status(error: FeatureFlagError) -> StatusCode {
    match error {
        FeatureFlagError::InvalidPercentage(_) => StatusCode::UNPROCESSABLE_ENTITY,
        _ => StatusCode::SERVICE_UNAVAILABLE,
    }
}

async fn update(
    State(flags): State<Arc<FeatureFlags>>,
    Path(flag): Path<String>,
    Json(change): Json<Change>,
) -> Result<StatusCode, StatusCode> {
    let result = match change {
        Change::Users(users) => flags.enable_for_users(&flag, users).await,
        Change::Groups(groups) => flags.enable_for_groups(&flag, groups).await,
        Change::Percentage(percentage) => flags.set_percentage(&flag, percentage).await,
    };
    result.map(|()| StatusCode::NO_CONTENT).map_err(status)
}

async fn delete(
    State(flags): State<Arc<FeatureFlags>>,
    Path(flag): Path<String>,
) -> Result<StatusCode, StatusCode> {
    flags
        .delete(&flag)
        .await
        .map(|()| StatusCode::NO_CONTENT)
        .map_err(status)
}

async fn evaluate(
    State(flags): State<Arc<FeatureFlags>>,
    Path((flag, user, group)): Path<(String, String, String)>,
) -> Result<Json<Evaluation>, StatusCode> {
    Ok(Json(Evaluation {
        user: flags
            .is_enabled_for_user(&flag, &user)
            .await
            .map_err(status)?,
        rollout: flags
            .is_enabled_for_percentage(&flag, &user)
            .await
            .map_err(status)?,
        group: flags
            .is_enabled_for_group(&flag, &group)
            .await
            .map_err(status)?,
    }))
}

async fn call(app: &Router, method: Method, path: &str, body: Body) -> Response {
    app.clone()
        .oneshot(
            Request::builder()
                .uri(path)
                .method(method)
                .header(header::CONTENT_TYPE, "application/json")
                .body(body)
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn put_change(app: &Router, change: Value) -> StatusCode {
    call(
        app,
        Method::PUT,
        "/flags/onboarding",
        Body::from(change.to_string()),
    )
    .await
    .status()
}

async fn evaluated(app: &Router, user: &str, group: &str) -> Evaluation {
    let path = format!("/flags/{FLAG}/{user}/{group}");
    let response = call(app, Method::GET, &path, Body::empty()).await;
    assert_eq!(response.status(), StatusCode::OK);
    serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap()
}

async fn prepare_rules(first: Arc<dyn FlagStorage>, second: Arc<dyn FlagStorage>) {
    let flags = Arc::new(FeatureFlags::with_storage(first.clone()));
    let replica = Arc::new(FeatureFlags::with_storage(second));
    let app_a = app(flags.clone());
    let app_b = app(replica.clone());

    let result = tokio::join!(
        put_change(&app_a, json!({"users":["explicit-user"]})),
        put_change(&app_b, json!({"groups":["staff"]})),
        put_change(&app_a, json!({"percentage":0.0})),
    );
    assert_eq!(
        result,
        (
            StatusCode::NO_CONTENT,
            StatusCode::NO_CONTENT,
            StatusCode::NO_CONTENT
        )
    );
    let config = replica.get_config(FLAG).await.unwrap().unwrap();
    assert_eq!(config.user_ids, ["explicit-user"]);
    assert_eq!(config.groups, ["staff"]);
    assert_eq!(config.percentage, Some(0.0));
    assert_eq!(
        evaluated(&app_b, "explicit-user", "staff").await,
        Evaluation {
            user: true,
            rollout: false,
            group: true
        }
    );
    assert_eq!(
        evaluated(&app_b, "visitor", "public").await,
        Evaluation {
            user: false,
            rollout: false,
            group: false
        }
    );

    // Two replacements of the same field have an order, and each is atomic.
    let (first_status, second_status) = tokio::join!(
        put_change(&app_a, json!({"users":["explicit-user","one"]})),
        put_change(&app_b, json!({"users":["explicit-user","two"]})),
    );
    assert_eq!(
        (first_status, second_status),
        (StatusCode::NO_CONTENT, StatusCode::NO_CONTENT)
    );
    let config = flags.get_config(FLAG).await.unwrap().unwrap();
    assert!(
        config.user_ids == ["explicit-user", "one"] || config.user_ids == ["explicit-user", "two"]
    );
    assert_eq!(config.groups, ["staff"]);
    assert_eq!(config.percentage, Some(0.0));

    for rejected in [-0.1, 100.01] {
        assert_eq!(
            put_change(&app_b, json!({"percentage":rejected})).await,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
    for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let result = first
            .set(FlagConfig::new(FLAG).enable().percentage(invalid))
            .await;
        assert!(matches!(
            result,
            Err(FeatureFlagError::InvalidPercentage(_))
        ));
    }
    assert_eq!(
        replica.get_config(FLAG).await.unwrap().unwrap().percentage,
        Some(0.0)
    );
    assert_eq!(
        put_change(&app_b, json!({"percentage":100.0})).await,
        StatusCode::NO_CONTENT
    );
    assert!(evaluated(&app_a, "visitor", "public").await.rollout);
    assert_eq!(
        put_change(&app_b, json!({"percentage":39.54})).await,
        StatusCode::NO_CONTENT
    );
    assert!(!evaluated(&app_a, "alice", "staff").await.rollout);
    assert_eq!(
        put_change(&app_a, json!({"percentage":39.55})).await,
        StatusCode::NO_CONTENT
    );
    assert!(evaluated(&app_b, "alice", "staff").await.rollout);
}

async fn after_restart(storage: Arc<dyn FlagStorage>, isolated_storage: Arc<dyn FlagStorage>) {
    let flags = Arc::new(FeatureFlags::with_storage(storage));
    let isolated = Arc::new(FeatureFlags::with_storage(isolated_storage));
    let restarted = app(flags.clone());
    let other_namespace = app(isolated.clone());
    assert_eq!(
        evaluated(&restarted, "alice", "public").await,
        Evaluation {
            user: true,
            rollout: true,
            group: false
        }
    );
    assert_eq!(
        evaluated(&restarted, "explicit-user", "staff").await,
        Evaluation {
            user: true,
            rollout: false,
            group: true
        }
    );
    assert!(!evaluated(&restarted, "bob", "public").await.user);
    assert!(!evaluated(&other_namespace, "alice", "staff").await.user);
    assert!(isolated.list().await.unwrap().is_empty());
    assert_eq!(flags.list().await.unwrap().len(), 1);
    flags
        .set_config(FlagConfig::new(FLAG).for_users(vec!["replacement".to_owned()]))
        .await
        .unwrap();
    let config = flags.get_config(FLAG).await.unwrap().unwrap();
    assert_eq!(config.percentage, None);
    assert!(config.groups.is_empty());
    assert_eq!(config.user_ids, ["replacement"]);
    assert_eq!(
        call(
            &restarted,
            Method::DELETE,
            "/flags/onboarding",
            Body::empty()
        )
        .await
        .status(),
        StatusCode::NO_CONTENT
    );
    assert!(flags.list().await.unwrap().is_empty());
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn sqlite_feature_flags_http_persist_across_restarts() {
    use rf_feature_flags::SqliteFlagStorage;
    use sqlx::{
        sqlite::{SqliteConnectOptions, SqliteJournalMode},
        SqlitePool,
    };
    use std::time::Duration;

    let directory = tempfile::tempdir().unwrap();
    let options = SqliteConnectOptions::new()
        .filename(directory.path().join("flags.sqlite3"))
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .busy_timeout(Duration::from_secs(5));
    let pool_a = SqlitePool::connect_with(options.clone()).await.unwrap();
    let pool_b = SqlitePool::connect_with(options.clone()).await.unwrap();
    let (first, second) = tokio::try_join!(
        SqliteFlagStorage::new(pool_a.clone(), NAMESPACE),
        SqliteFlagStorage::new(pool_b.clone(), NAMESPACE),
    )
    .unwrap();
    prepare_rules(Arc::new(first), Arc::new(second)).await;
    pool_a.close().await;
    pool_b.close().await;

    let pool = SqlitePool::connect_with(options).await.unwrap();
    assert!(SqliteFlagStorage::new(pool.clone(), "").await.is_err());
    let restarted = SqliteFlagStorage::new(pool.clone(), NAMESPACE)
        .await
        .unwrap();
    let isolated = SqliteFlagStorage::new(pool.clone(), "another-app")
        .await
        .unwrap();
    after_restart(Arc::new(restarted), Arc::new(isolated)).await;
    pool.close().await;
}

#[cfg(feature = "storage-postgres")]
#[tokio::test]
#[ignore = "requires PostgreSQL and RF_FEATURE_FLAGS_TEST_POSTGRES_URL"]
async fn postgres_feature_flags_http_persist_across_restarts() {
    use rf_feature_flags::PostgresFlagStorage;
    use sqlx::{postgres::PgConnectOptions, PgPool};

    let url = std::env::var("RF_FEATURE_FLAGS_TEST_POSTGRES_URL")
        .expect("provide a PostgreSQL test database");
    let options: PgConnectOptions = url.parse().unwrap();
    let admin = PgPool::connect_with(options.clone()).await.unwrap();
    let transaction_id: i64 = sqlx::query_scalar("SELECT txid_current()")
        .fetch_one(&admin)
        .await
        .unwrap();
    // This identifier consists only of a fixed prefix and a numeric transaction ID.
    let schema = format!("rf_flags_{transaction_id}");
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await
        .unwrap();
    let options = options.options([("search_path", schema.as_str())]);
    let pool_a = PgPool::connect_with(options.clone()).await.unwrap();
    let pool_b = PgPool::connect_with(options.clone()).await.unwrap();
    let (first, second) = tokio::try_join!(
        PostgresFlagStorage::new(pool_a.clone(), NAMESPACE),
        PostgresFlagStorage::new(pool_b.clone(), NAMESPACE),
    )
    .unwrap();
    prepare_rules(Arc::new(first), Arc::new(second)).await;
    pool_a.close().await;
    pool_b.close().await;

    let pool = PgPool::connect_with(options).await.unwrap();
    assert!(PostgresFlagStorage::new(pool.clone(), "").await.is_err());
    let restarted = PostgresFlagStorage::new(pool.clone(), NAMESPACE)
        .await
        .unwrap();
    let isolated = PostgresFlagStorage::new(pool.clone(), "another-app")
        .await
        .unwrap();
    after_restart(Arc::new(restarted), Arc::new(isolated)).await;
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
}
