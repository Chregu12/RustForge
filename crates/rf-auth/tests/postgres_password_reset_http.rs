#![cfg(feature = "password-reset-postgres")]

use async_trait::async_trait;
use axum::{
    body::{to_bytes, Body},
    http::{header, Request, StatusCode},
    Router,
};
use rf_auth::{
    password_reset::{
        persistent_password_reset_routes_with_policy, PostgresPasswordResetAccounts,
        PostgresPasswordResetStore, ResetAccount, ResetPolicy,
    },
    PasswordHasher,
};
use rf_mail::{Address, MemoryMailer};
use serde_json::{json, Value};
use sqlx::{postgres::PgConnectOptions, PgConnection, PgPool};
use std::{sync::Arc, time::Duration};
use tokio::task::JoinHandle;
use tower::ServiceExt;
use uuid::Uuid;

const EMAIL: &str = "account@example.com";
const RESET_URL: &str = "https://app.rustforge.test/reset-password";
const PASSWORD_A: &str = "first replacement passphrase";
const PASSWORD_B: &str = "second replacement passphrase";

struct TestDatabase {
    admin: PgPool,
    options: PgConnectOptions,
    schema: String,
}

impl TestDatabase {
    async fn new() -> (Self, PgPool) {
        let url = std::env::var("RF_AUTH_TEST_POSTGRES_URL")
            .expect("set RF_AUTH_TEST_POSTGRES_URL to a PostgreSQL test database");
        let options: PgConnectOptions = url.parse().unwrap();
        let admin = PgPool::connect_with(options.clone()).await.unwrap();
        let schema = format!("rf_auth_reset_{}", Uuid::new_v4().simple());
        sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&admin)
            .await
            .unwrap();
        let options = options.options([("search_path", schema.as_str())]);
        let database = Self {
            admin,
            options,
            schema,
        };
        let pool = database.open().await;
        sqlx::query(
            "CREATE TABLE accounts (
                id BIGINT PRIMARY KEY,
                email TEXT NOT NULL UNIQUE,
                password_hash TEXT NOT NULL,
                credential_version BIGINT NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO accounts VALUES (1, $1, 'original-fixture-hash', 7)")
            .bind(EMAIL)
            .execute(&pool)
            .await
            .unwrap();
        (database, pool)
    }

    async fn open(&self) -> PgPool {
        PgPool::connect_with(self.options.clone()).await.unwrap()
    }

    async fn close(self) {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA {} CASCADE",
            self.schema
        )))
        .execute(&self.admin)
        .await
        .unwrap();
        self.admin.close().await;
    }
}

struct Accounts;

#[async_trait]
impl PostgresPasswordResetAccounts for Accounts {
    async fn find_reset_account(
        &self,
        connection: &mut PgConnection,
        email: &str,
    ) -> sqlx::Result<Option<ResetAccount>> {
        let account: Option<(i64, String, i64)> = sqlx::query_as(
            "SELECT id, email, credential_version FROM accounts WHERE email = lower($1)",
        )
        .bind(email)
        .fetch_optional(connection)
        .await?;
        Ok(account.map(|(id, email, credential_version)| ResetAccount {
            id,
            email,
            credential_version,
        }))
    }

    async fn replace_password(
        &self,
        connection: &mut PgConnection,
        account_id: i64,
        credential_version: i64,
        password_hash: &str,
    ) -> sqlx::Result<bool> {
        let result = sqlx::query(
            "UPDATE accounts SET password_hash = $1, credential_version = credential_version + 1
             WHERE id = $2 AND credential_version = $3",
        )
        .bind(password_hash)
        .bind(account_id)
        .bind(credential_version)
        .execute(connection)
        .await?;
        Ok(result.rows_affected() == 1)
    }
}

fn reset_app(
    store: Arc<PostgresPasswordResetStore<Accounts>>,
    mailer: Arc<MemoryMailer>,
) -> (Router, JoinHandle<()>) {
    let policy = ResetPolicy::new(
        Duration::from_secs(120),
        Duration::from_secs(60),
        PasswordHasher::bcrypt(4).unwrap(),
    )
    .unwrap()
    .require_confirmation();
    persistent_password_reset_routes_with_policy(
        store,
        mailer,
        RESET_URL,
        Address::new("sender@example.com"),
        policy,
    )
    .unwrap()
}

async fn post(app: &Router, path: &str, payload: Value) -> StatusCode {
    let response = app
        .clone()
        .oneshot(
            Request::post(path)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let status = response.status();
    if status == StatusCode::ACCEPTED || status == StatusCode::NO_CONTENT {
        assert!(to_bytes(response.into_body(), 1024)
            .await
            .unwrap()
            .is_empty());
    }
    status
}

async fn request_reset(app: &Router, email: &str) -> StatusCode {
    post(app, "/password/reset/request", json!({"email": email})).await
}

async fn redeem(app: &Router, token: &str, password: &str) -> StatusCode {
    post(
        app,
        "/password/reset",
        json!({"token": token, "new_password": password, "new_password_confirmation": password}),
    )
    .await
}

fn mail_token(mailer: &MemoryMailer) -> String {
    let mail = mailer.last_message().expect("captured reset mail");
    assert_eq!(mail.to[0].email, EMAIL);
    let prefix = format!("{RESET_URL}?token=");
    mail.text()
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix(&prefix))
        .expect("configured reset link")
        .to_owned()
}

async fn credentials(pool: &PgPool) -> (String, i64) {
    sqlx::query_as("SELECT password_hash, credential_version FROM accounts WHERE id = 1")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires PostgreSQL and RF_AUTH_TEST_POSTGRES_URL"]
async fn concurrent_postgres_replicas_throttle_and_redeem_once_across_restarts() {
    let (database, pool_a) = TestDatabase::new().await;
    let pool_b = database.open().await;
    let (store_a, store_b) = tokio::try_join!(
        PostgresPasswordResetStore::new(pool_a.clone(), Accounts),
        PostgresPasswordResetStore::new(pool_b.clone(), Accounts),
    )
    .unwrap();
    let mailer = Arc::new(MemoryMailer::new());
    let (app_a, delivery_a) = reset_app(Arc::new(store_a), mailer.clone());
    let (app_b, delivery_b) = reset_app(Arc::new(store_b), mailer.clone());
    assert_eq!(
        request_reset(&app_b, "unknown@example.com").await,
        StatusCode::ACCEPTED
    );
    assert_eq!(
        tokio::join!(
            request_reset(&app_a, "ACCOUNT@example.com"),
            request_reset(&app_b, EMAIL)
        ),
        (StatusCode::ACCEPTED, StatusCode::ACCEPTED)
    );
    drop((app_a, app_b));
    tokio::try_join!(delivery_a, delivery_b).unwrap();
    assert_eq!(mailer.sent_count(), 1);
    let token = mail_token(&mailer);
    let digest: Vec<u8> = sqlx::query_scalar("SELECT digest FROM rf_password_reset_tokens")
        .fetch_one(&pool_a)
        .await
        .unwrap();
    assert_eq!(digest.len(), 32);
    let lifetime: i32 = sqlx::query_scalar(
        "SELECT EXTRACT(EPOCH FROM expires_at - issued_at)::INTEGER FROM rf_password_reset_tokens",
    )
    .fetch_one(&pool_a)
    .await
    .unwrap();
    assert_eq!(lifetime, 120);
    pool_a.close().await;
    pool_b.close().await;

    let pool_a = database.open().await;
    let pool_b = database.open().await;
    let (store_a, store_b) = tokio::try_join!(
        PostgresPasswordResetStore::new(pool_a.clone(), Accounts),
        PostgresPasswordResetStore::new(pool_b.clone(), Accounts),
    )
    .unwrap();
    let (app_a, delivery_a) = reset_app(Arc::new(store_a), mailer.clone());
    let (app_b, delivery_b) = reset_app(Arc::new(store_b), mailer.clone());
    assert_eq!(
        post(
            &app_a,
            "/password/reset",
            json!({
                "token": token, "new_password": PASSWORD_A, "new_password_confirmation": PASSWORD_B,
            })
        )
        .await,
        StatusCode::BAD_REQUEST
    );
    let winner = match tokio::join!(
        redeem(&app_a, &token, PASSWORD_A),
        redeem(&app_b, &token, PASSWORD_B)
    ) {
        (StatusCode::NO_CONTENT, StatusCode::BAD_REQUEST) => PASSWORD_A,
        (StatusCode::BAD_REQUEST, StatusCode::NO_CONTENT) => PASSWORD_B,
        result => panic!("expected one successful redemption, got {result:?}"),
    };
    assert_eq!(
        redeem(&app_a, &token, PASSWORD_A).await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(request_reset(&app_b, EMAIL).await, StatusCode::ACCEPTED);
    drop((app_a, app_b));
    tokio::try_join!(delivery_a, delivery_b).unwrap();
    assert_eq!(mailer.sent_count(), 1);
    let (hash, version) = credentials(&pool_a).await;
    assert_eq!(version, 8);
    assert!(!PasswordHasher::bcrypt(4)
        .unwrap()
        .needs_rehash(&hash)
        .unwrap());
    assert!(PasswordHasher::argon2()
        .unwrap()
        .verify(winner, &hash)
        .unwrap());
    pool_a.close().await;
    pool_b.close().await;
    database.close().await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL and RF_AUTH_TEST_POSTGRES_URL"]
async fn postgres_rolls_back_a_failed_token_consumption_and_rejects_stale_links() {
    let (database, pool) = TestDatabase::new().await;
    let store = Arc::new(
        PostgresPasswordResetStore::new(pool.clone(), Accounts)
            .await
            .unwrap(),
    );
    let mailer = Arc::new(MemoryMailer::new());
    let (app, delivery) = reset_app(store.clone(), mailer.clone());
    assert_eq!(request_reset(&app, EMAIL).await, StatusCode::ACCEPTED);
    drop(app);
    delivery.await.unwrap();
    let token = mail_token(&mailer);

    sqlx::query("ALTER TABLE rf_password_reset_tokens ALTER COLUMN digest SET NOT NULL")
        .execute(&pool)
        .await
        .unwrap();
    let (app, delivery) = reset_app(store.clone(), mailer.clone());
    assert_eq!(
        redeem(&app, &token, PASSWORD_A).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        credentials(&pool).await,
        ("original-fixture-hash".to_owned(), 7)
    );
    sqlx::query("ALTER TABLE rf_password_reset_tokens ALTER COLUMN digest DROP NOT NULL")
        .execute(&pool)
        .await
        .unwrap();

    sqlx::query("UPDATE accounts SET credential_version = 8 WHERE id = 1")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        redeem(&app, &token, PASSWORD_A).await,
        StatusCode::BAD_REQUEST
    );
    sqlx::query("UPDATE rf_password_reset_tokens SET issued_at = '-infinity'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(request_reset(&app, EMAIL).await, StatusCode::ACCEPTED);
    drop(app);
    delivery.await.unwrap();
    assert_eq!(mailer.sent_count(), 2);
    let replacement_token = mail_token(&mailer);
    assert_ne!(token, replacement_token);

    let (app, delivery) = reset_app(store.clone(), mailer);
    assert_eq!(
        redeem(&app, &token, PASSWORD_A).await,
        StatusCode::BAD_REQUEST
    );
    sqlx::query("UPDATE rf_password_reset_tokens SET expires_at = '-infinity'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        redeem(&app, &replacement_token, PASSWORD_A).await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(store.prune_expired().await.unwrap(), 1);
    assert_eq!(
        credentials(&pool).await,
        ("original-fixture-hash".to_owned(), 8)
    );
    drop(app);
    tokio::time::timeout(Duration::from_secs(5), delivery)
        .await
        .unwrap()
        .unwrap();
    drop(store);
    pool.close().await;
    database.close().await;
}
