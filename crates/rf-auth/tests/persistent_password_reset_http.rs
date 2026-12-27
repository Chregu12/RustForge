#![cfg(feature = "password-reset-sqlite")]

use async_trait::async_trait;
use axum::{
    body::{to_bytes, Body},
    http::{header::CACHE_CONTROL, Request, StatusCode},
    response::Response,
    Router,
};
use rf_auth::{
    password_reset::{
        persistent_password_reset_routes, ResetAccount, SqlitePasswordResetAccounts,
        SqlitePasswordResetStore,
    },
    PasswordHasher,
};
use rf_mail::{Address, Mail, MailError, Mailer, MemoryMailer};
use serde_json::{json, Value};
use sqlx::{
    sqlite::{SqliteConnectOptions, SqliteJournalMode},
    SqliteConnection, SqlitePool,
};
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::{sync::Notify, task::JoinHandle};
use tower::ServiceExt;
use uuid::Uuid;

const RESET_URL: &str = "https://app.rustforge.test/reset-password";
const EMAIL: &str = "account@example.com";
const PASSWORD_A: &str = "a new fixture passphrase";
const PASSWORD_B: &str = "another new passphrase";

struct TestDatabase(PathBuf);

impl TestDatabase {
    async fn new() -> (Self, SqlitePool) {
        let directory = std::env::temp_dir().join(format!("rf-reset-{}", Uuid::new_v4()));
        std::fs::create_dir(&directory).unwrap();
        let database = Self(directory);
        let pool = database.open().await;
        sqlx::query(
            "CREATE TABLE accounts (
                id INTEGER PRIMARY KEY,
                email TEXT NOT NULL UNIQUE COLLATE NOCASE,
                password_hash TEXT NOT NULL,
                credential_version INTEGER NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO accounts VALUES (1, ?, 'old-fixture-hash', 7)")
            .bind(EMAIL)
            .execute(&pool)
            .await
            .unwrap();
        (database, pool)
    }

    async fn open(&self) -> SqlitePool {
        SqlitePool::connect_with(
            SqliteConnectOptions::new()
                .filename(self.0.join("accounts.sqlite3"))
                .create_if_missing(true)
                .journal_mode(SqliteJournalMode::Wal)
                .busy_timeout(Duration::from_secs(5)),
        )
        .await
        .unwrap()
    }
}

impl Drop for TestDatabase {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Accounts;

#[async_trait]
impl SqlitePasswordResetAccounts for Accounts {
    async fn find_reset_account(
        &self,
        connection: &mut SqliteConnection,
        email: &str,
    ) -> sqlx::Result<Option<ResetAccount>> {
        let account: Option<(i64, String, i64)> =
            sqlx::query_as("SELECT id, email, credential_version FROM accounts WHERE email = ?")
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
        connection: &mut SqliteConnection,
        account_id: i64,
        credential_version: i64,
        password_hash: &str,
    ) -> sqlx::Result<bool> {
        let result = sqlx::query(
            "UPDATE accounts SET password_hash = ?, credential_version = credential_version + 1
             WHERE id = ? AND credential_version = ?",
        )
        .bind(password_hash)
        .bind(account_id)
        .bind(credential_version)
        .execute(connection)
        .await?;
        Ok(result.rows_affected() == 1)
    }
}

async fn reset_app(pool: &SqlitePool, mailer: Arc<MemoryMailer>) -> (Router, JoinHandle<()>) {
    let store = Arc::new(
        SqlitePasswordResetStore::new(pool.clone(), Accounts)
            .await
            .unwrap(),
    );
    persistent_password_reset_routes(store, mailer, RESET_URL, Address::new("sender@example.com"))
        .unwrap()
}

async fn post(app: &Router, route: &str, payload: Value) -> Response {
    let response = app
        .clone()
        .oneshot(
            Request::post(route)
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.headers()[CACHE_CONTROL], "no-store");
    response
}

async fn request(app: &Router, email: &str) -> Response {
    post(app, "/password/reset/request", json!({"email": email})).await
}

async fn redeem(app: &Router, token: &str, password: &str) -> StatusCode {
    post(
        app,
        "/password/reset",
        json!({"token": token, "new_password": password}),
    )
    .await
    .status()
}

fn mail_token(mailer: &MemoryMailer) -> String {
    let message = mailer.last_message().expect("captured reset mail");
    assert_eq!(message.to[0].email, EMAIL);
    let prefix = format!("{RESET_URL}?token=");
    message
        .text()
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix(&prefix))
        .expect("configured reset link")
        .to_owned()
}

async fn stored_credentials(pool: &SqlitePool) -> (String, i64) {
    sqlx::query_as("SELECT password_hash, credential_version FROM accounts WHERE id = 1")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn file_store_allows_one_redemption_across_pools_and_restarts() {
    let (database, initial_pool) = TestDatabase::new().await;
    let mailer = Arc::new(MemoryMailer::new());
    let (app, delivery) = reset_app(&initial_pool, mailer.clone()).await;

    for email in ["unknown@example.com", "ACCOUNT@example.com", EMAIL] {
        let response = request(&app, email).await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        assert!(to_bytes(response.into_body(), 1024)
            .await
            .unwrap()
            .is_empty());
    }
    drop(app);
    delivery.await.unwrap();
    assert_eq!(mailer.sent_count(), 1);
    let token = mail_token(&mailer);
    let stored: Vec<u8> = sqlx::query_scalar("SELECT digest FROM rf_password_reset_tokens")
        .fetch_one(&initial_pool)
        .await
        .unwrap();
    assert_eq!(stored.len(), 32);
    initial_pool.close().await;

    let pool_a = database.open().await;
    let pool_b = database.open().await;
    let (app_a, delivery_a) = reset_app(&pool_a, mailer.clone()).await;
    let (app_b, delivery_b) = reset_app(&pool_b, mailer.clone()).await;
    let (first, second) = tokio::join!(
        redeem(&app_a, &token, PASSWORD_A),
        redeem(&app_b, &token, PASSWORD_B)
    );
    let winning_password = match (first, second) {
        (StatusCode::NO_CONTENT, StatusCode::BAD_REQUEST) => PASSWORD_A,
        (StatusCode::BAD_REQUEST, StatusCode::NO_CONTENT) => PASSWORD_B,
        result => panic!("expected exactly one redemption, got {result:?}"),
    };
    drop((app_a, app_b));
    delivery_a.await.unwrap();
    delivery_b.await.unwrap();
    pool_a.close().await;
    pool_b.close().await;

    let final_pool = database.open().await;
    let (app, delivery) = reset_app(&final_pool, mailer.clone()).await;
    assert_eq!(
        redeem(&app, &token, PASSWORD_B).await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(request(&app, EMAIL).await.status(), StatusCode::ACCEPTED);
    let (hash, version) = stored_credentials(&final_pool).await;
    assert_eq!(version, 8);
    assert!(PasswordHasher::argon2()
        .unwrap()
        .verify(winning_password, &hash)
        .unwrap());
    drop(app);
    delivery.await.unwrap();
    assert_eq!(mailer.sent_count(), 1);
    final_pool.close().await;
}

#[tokio::test]
async fn failed_token_consumption_rolls_back_the_account_password() {
    let (_database, pool) = TestDatabase::new().await;
    let mailer = Arc::new(MemoryMailer::new());
    let (app, delivery) = reset_app(&pool, mailer.clone()).await;
    assert_eq!(request(&app, EMAIL).await.status(), StatusCode::ACCEPTED);
    drop(app);
    delivery.await.unwrap();
    let token = mail_token(&mailer);

    sqlx::query(
        "CREATE TRIGGER prohibit_consume BEFORE UPDATE OF digest ON rf_password_reset_tokens
         WHEN NEW.digest IS NULL BEGIN SELECT RAISE(ABORT, 'test consume failure'); END",
    )
    .execute(&pool)
    .await
    .unwrap();
    let (app, delivery) = reset_app(&pool, mailer).await;
    assert_eq!(
        redeem(&app, &token, "too short").await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        redeem(&app, &token, PASSWORD_A).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        stored_credentials(&pool).await,
        ("old-fixture-hash".to_owned(), 7)
    );

    sqlx::query("DROP TRIGGER prohibit_consume")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        redeem(&app, &token, PASSWORD_B).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(stored_credentials(&pool).await.1, 8);
    drop(app);
    delivery.await.unwrap();
    pool.close().await;
}

#[tokio::test]
async fn credential_changes_and_expiry_invalidate_existing_links() {
    let (database, pool) = TestDatabase::new().await;
    let mailer = Arc::new(MemoryMailer::new());
    let (app, delivery) = reset_app(&pool, mailer.clone()).await;
    assert_eq!(request(&app, EMAIL).await.status(), StatusCode::ACCEPTED);
    drop(app);
    delivery.await.unwrap();
    let first_token = mail_token(&mailer);
    sqlx::query("UPDATE accounts SET credential_version = 8 WHERE id = 1")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;

    let pool = database.open().await;
    let (app, delivery) = reset_app(&pool, mailer.clone()).await;
    assert_eq!(
        redeem(&app, &first_token, PASSWORD_A).await,
        StatusCode::BAD_REQUEST
    );
    sqlx::query("UPDATE rf_password_reset_tokens SET issued_at = 0")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(request(&app, EMAIL).await.status(), StatusCode::ACCEPTED);
    drop(app);
    delivery.await.unwrap();
    assert_eq!(mailer.sent_count(), 2);
    let second_token = mail_token(&mailer);
    assert!(first_token != second_token);

    let store = Arc::new(
        SqlitePasswordResetStore::new(pool.clone(), Accounts)
            .await
            .unwrap(),
    );
    let (app, delivery) = persistent_password_reset_routes(
        store.clone(),
        mailer,
        RESET_URL,
        Address::new("sender@example.com"),
    )
    .unwrap();
    assert_eq!(
        redeem(&app, &first_token, PASSWORD_A).await,
        StatusCode::BAD_REQUEST
    );
    sqlx::query("UPDATE rf_password_reset_tokens SET expires_at = 0")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        redeem(&app, &second_token, PASSWORD_A).await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(store.prune_expired().await.unwrap(), 1);
    assert_eq!(
        stored_credentials(&pool).await,
        ("old-fixture-hash".to_owned(), 8)
    );
    drop(app);
    delivery.await.unwrap();
    drop(store);
    pool.close().await;
}

#[derive(Default)]
struct PausedMailer {
    started: Notify,
    release: Notify,
}

#[async_trait]
impl Mailer for PausedMailer {
    async fn send(&self, _mail: Mail) -> Result<(), MailError> {
        self.started.notify_one();
        self.release.notified().await;
        Ok(())
    }
}

#[tokio::test]
async fn reset_routes_validate_the_form_url_and_signal_delivery_backpressure() {
    let (_database, pool) = TestDatabase::new().await;
    let store = Arc::new(
        SqlitePasswordResetStore::new(pool.clone(), Accounts)
            .await
            .unwrap(),
    );
    let mailer = Arc::new(PausedMailer::default());
    let sender = Address::new("sender@example.com");
    for invalid_url in [
        "/reset-password",
        "http://app.rustforge.test/reset-password",
        "https://user@app.rustforge.test/reset-password",
        "https://app.rustforge.test/reset-password?next=/",
        "https://app.rustforge.test/reset-password#fragment",
    ] {
        assert!(persistent_password_reset_routes(
            store.clone(),
            mailer.clone(),
            invalid_url,
            sender.clone(),
        )
        .is_err());
    }

    let (app, delivery) =
        persistent_password_reset_routes(store, mailer.clone(), RESET_URL, sender).unwrap();
    assert_eq!(request(&app, EMAIL).await.status(), StatusCode::ACCEPTED);
    tokio::time::timeout(Duration::from_secs(5), mailer.started.notified())
        .await
        .unwrap();
    let mut accepted = 0;
    for _ in 0..100 {
        match request(&app, "unknown@example.com").await.status() {
            StatusCode::ACCEPTED => accepted += 1,
            StatusCode::SERVICE_UNAVAILABLE => break,
            status => panic!("unexpected reset queue status: {status}"),
        }
    }
    assert!((1..100).contains(&accepted));
    assert_eq!(
        request(&app, EMAIL).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    drop(app);
    mailer.release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), delivery)
        .await
        .unwrap()
        .unwrap();
    pool.close().await;
}
