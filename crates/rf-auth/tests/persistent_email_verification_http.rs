#![cfg(any(
    feature = "email-verification-sqlite",
    feature = "email-verification-postgres"
))]

use async_trait::async_trait;
use axum::{
    body::Body,
    http::{header, Method, Request, StatusCode},
    middleware::from_fn,
    Router,
};
use rf_auth::{
    require_auth_with,
    verification::{
        persistent_email_confirmation_routes, EmailVerification, EmailVerificationAccount,
        EmailVerificationAttempt, SqlEmailVerificationAccounts, SqlEmailVerificationRevocation,
        SqlEmailVerificationStore,
    },
    Claims, JwtManager,
};
use rf_mail::{Address, MemoryMailer};
use sqlx::{Database, Pool};
use std::sync::Arc;
use tower::ServiceExt;
use uuid::Uuid;

const ORIGIN: &str = "https://app.example.test";
const EMAIL: &str = "account@example.test";
const OTHER_EMAIL: &str = "other@example.test";
const NEW_EMAIL: &str = "next@example.test";
const SECRET: &str = "local account verification fixture secret";

struct Accounts;

#[async_trait]
trait TestAccounts<DB: Database>: SqlEmailVerificationRevocation<DB> {
    async fn setup(&self, pool: &Pool<DB>);
    async fn update_email(&self, pool: &Pool<DB>, id: i64, email: &str);
    async fn verified(&self, pool: &Pool<DB>) -> Vec<i64>;
}

macro_rules! test_accounts {
    ($driver:ty, $collation:literal) => {
        #[async_trait]
        impl SqlEmailVerificationAccounts<$driver> for Accounts {
            async fn pending_account(
                &self,
                connection: &mut <$driver as Database>::Connection,
                id: i64,
            ) -> sqlx::Result<Option<EmailVerificationAccount>> {
                let account: Option<(String, i64)> = sqlx::query_as(
                    "SELECT email, email_revision FROM accounts WHERE id = $1 AND NOT verified",
                )
                .bind(id)
                .fetch_optional(connection)
                .await?;
                Ok(
                    account.map(|(email, email_revision)| EmailVerificationAccount {
                        email,
                        email_revision,
                    }),
                )
            }

            async fn mark_verified(
                &self,
                connection: &mut <$driver as Database>::Connection,
                attempt: &EmailVerificationAttempt,
            ) -> sqlx::Result<bool> {
                let result = sqlx::query(concat!(
                    "UPDATE accounts SET verified = TRUE WHERE id = $1 AND email COLLATE ",
                    $collation,
                    " = $2 AND email_revision = $3 AND NOT verified",
                ))
                .bind(attempt.account_id)
                .bind(&attempt.email)
                .bind(attempt.email_revision)
                .execute(connection)
                .await?;
                Ok(result.rows_affected() == 1)
            }
        }

        #[async_trait]
        impl SqlEmailVerificationRevocation<$driver> for Accounts {
            async fn mark_unverified(
                &self,
                connection: &mut <$driver as Database>::Connection,
                id: i64,
            ) -> sqlx::Result<bool> {
                let result = sqlx::query(
                    "UPDATE accounts SET verified = FALSE, email_revision = email_revision + 1
                     WHERE id = $1",
                )
                .bind(id)
                .execute(connection)
                .await?;
                Ok(result.rows_affected() == 1)
            }
        }

        #[async_trait]
        impl TestAccounts<$driver> for Accounts {
            async fn setup(&self, pool: &Pool<$driver>) {
                sqlx::query(
                    "CREATE TABLE accounts (
                        id BIGINT PRIMARY KEY,
                        email TEXT NOT NULL UNIQUE,
                        email_revision BIGINT NOT NULL,
                        verified BOOLEAN NOT NULL
                    )",
                )
                .execute(pool)
                .await
                .unwrap();
                sqlx::query("INSERT INTO accounts VALUES (1, $1, 7, FALSE), (2, $2, 7, FALSE)")
                    .bind(EMAIL)
                    .bind(OTHER_EMAIL)
                    .execute(pool)
                    .await
                    .unwrap();
            }

            async fn update_email(&self, pool: &Pool<$driver>, id: i64, email: &str) {
                sqlx::query(
                    "UPDATE accounts SET email = $1, email_revision = email_revision + 1,
                     verified = FALSE WHERE id = $2",
                )
                .bind(email)
                .bind(id)
                .execute(pool)
                .await
                .unwrap();
            }

            async fn verified(&self, pool: &Pool<$driver>) -> Vec<i64> {
                sqlx::query_scalar("SELECT id FROM accounts WHERE verified ORDER BY id")
                    .fetch_all(pool)
                    .await
                    .unwrap()
            }
        }
    };
}

#[cfg(feature = "email-verification-sqlite")]
test_accounts!(sqlx::Sqlite, "BINARY");
#[cfg(feature = "email-verification-postgres")]
test_accounts!(sqlx::Postgres, "\"C\"");

fn app<DB: Database>(pool: &Pool<DB>, jwt: &Arc<JwtManager>, mailer: &Arc<MemoryMailer>) -> Router
where
    Accounts: SqlEmailVerificationAccounts<DB>,
{
    persistent_email_confirmation_routes(
        Arc::new(EmailVerification::with_default_ttl(SECRET.to_owned())),
        Arc::new(SqlEmailVerificationStore::new(pool.clone(), Accounts)),
        mailer.clone(),
        ORIGIN,
        Address::new("sender@example.test"),
    )
    .unwrap()
    .route_layer(from_fn(require_auth_with(jwt.clone())))
}

fn auth_token(jwt: &JwtManager, id: i32) -> String {
    jwt.generate_token(&Claims::new(
        id,
        "stale-claim@example.test".to_owned(),
        vec![],
        1,
    ))
    .unwrap()
}

async fn request(app: &Router, method: Method, path: &str, auth: Option<&str>) -> StatusCode {
    let mut request = Request::builder().method(method.clone()).uri(path);
    if let Some(auth) = auth {
        request = request.header(header::AUTHORIZATION, format!("Bearer {auth}"));
    }
    let body = if method == Method::POST {
        // Any supplied account ID and email must be ignored.
        request = request.header(header::CONTENT_TYPE, "application/json");
        Body::from(r#"{"user_id":2,"email":"caller-input@example.test"}"#)
    } else {
        Body::empty()
    };
    let response = app
        .clone()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();
    if response.status() != StatusCode::UNAUTHORIZED {
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        assert_eq!(response.headers()[header::REFERRER_POLICY], "no-referrer");
    }
    response.status()
}

async fn send_link(app: &Router, auth: Option<&str>) -> StatusCode {
    request(app, Method::POST, "/email/verify/send", auth).await
}

async fn confirm(app: &Router, link: &str, auth: Option<&str>) -> StatusCode {
    request(app, Method::POST, link, auth).await
}

async fn open_browser_link(app: Router, path: &str, token: &str) {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let reply = tokio::time::timeout(std::time::Duration::from_secs(8), async {
        let mut socket = TcpStream::connect(address).await.unwrap();
        socket.write_all(format!(
            "GET {path} HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
        ).as_bytes()).await.unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).await.unwrap();
        response
    }).await.unwrap();
    assert!(reply.starts_with("HTTP/1.1 200 "));
    assert!(reply.contains("cache-control: no-store"));
    assert!(reply.contains("Verify email"));
    assert!(!reply.contains(token));
    server.abort();
    let _ = server.await;
}

fn received_link(mailer: &MemoryMailer, expected_address: &str) -> String {
    let mail = mailer.last_message().unwrap();
    assert_eq!(mail.to[0].email, expected_address);
    assert_eq!(mail.from.email, "sender@example.test");
    let link = mail
        .text()
        .unwrap()
        .lines()
        .last()
        .unwrap()
        .strip_prefix(ORIGIN)
        .unwrap();
    assert!(link.starts_with("/email/verify?token="));
    link.to_owned()
}

async fn verify_workflow<DB, Open, FuturePool>(open: Open)
where
    DB: Database,
    Open: Fn() -> FuturePool,
    FuturePool: std::future::Future<Output = Pool<DB>>,
    Accounts: TestAccounts<DB>,
{
    let first_pool = open().await;
    Accounts.setup(&first_pool).await;
    let jwt = Arc::new(JwtManager::new(SECRET).unwrap());
    let actor = auth_token(&jwt, 1);
    let other = auth_token(&jwt, 2);
    let missing = auth_token(&jwt, 3);
    let mailer = Arc::new(MemoryMailer::new());
    let first_app = app(&first_pool, &jwt, &mailer);
    assert_eq!(send_link(&first_app, None).await, StatusCode::UNAUTHORIZED);
    assert_eq!(
        send_link(&first_app, Some(&missing)).await,
        StatusCode::ACCEPTED
    );
    assert_eq!(mailer.sent_count(), 0);
    assert_eq!(
        send_link(&first_app, Some(&actor)).await,
        StatusCode::ACCEPTED
    );
    let old_link = received_link(&mailer, EMAIL);
    open_browser_link(first_app.clone(), &old_link, &actor).await;
    assert!(Accounts.verified(&first_pool).await.is_empty());
    assert_eq!(
        confirm(&first_app, &old_link, None).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        confirm(&first_app, &old_link, Some(&other)).await,
        StatusCode::BAD_REQUEST
    );

    let legacy = EmailVerification::with_default_ttl(SECRET.to_owned())
        .generate_token(1, EMAIL)
        .unwrap();
    assert_eq!(
        confirm(
            &first_app,
            &format!("/email/verify?token={legacy}"),
            Some(&actor)
        )
        .await,
        StatusCode::BAD_REQUEST
    );

    // Give the former address to a different account, then let the original
    // account take it back. The old revision stays invalid in both cases.
    Accounts.update_email(&first_pool, 1, NEW_EMAIL).await;
    Accounts.update_email(&first_pool, 2, EMAIL).await;
    assert_eq!(
        confirm(&first_app, &old_link, Some(&actor)).await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        confirm(&first_app, &old_link, Some(&other)).await,
        StatusCode::BAD_REQUEST
    );
    Accounts.update_email(&first_pool, 2, OTHER_EMAIL).await;
    Accounts.update_email(&first_pool, 1, EMAIL).await;
    assert_eq!(
        confirm(&first_app, &old_link, Some(&actor)).await,
        StatusCode::BAD_REQUEST
    );
    assert!(Accounts.verified(&first_pool).await.is_empty());

    assert_eq!(
        send_link(&first_app, Some(&actor)).await,
        StatusCode::ACCEPTED
    );
    let current_link = received_link(&mailer, EMAIL);
    assert_ne!(old_link, current_link);
    drop(first_app);
    first_pool.close().await;

    let pool_a = open().await;
    let pool_b = open().await;
    let app_a = app(&pool_a, &jwt, &mailer);
    let app_b = app(&pool_b, &jwt, &mailer);
    let (first, second) = tokio::join!(
        confirm(&app_a, &current_link, Some(&actor)),
        confirm(&app_b, &current_link, Some(&actor))
    );
    match (first, second) {
        (StatusCode::NO_CONTENT, StatusCode::BAD_REQUEST)
        | (StatusCode::BAD_REQUEST, StatusCode::NO_CONTENT) => {}
        status => panic!("expected one successful transition, got {status:?}"),
    }
    drop((app_a, app_b));
    pool_a.close().await;
    pool_b.close().await;

    let reopened = open().await;
    assert_eq!(Accounts.verified(&reopened).await, vec![1]);
    let reopened_app = app(&reopened, &jwt, &mailer);
    assert_eq!(
        confirm(&reopened_app, &current_link, Some(&actor)).await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        send_link(&reopened_app, Some(&actor)).await,
        StatusCode::ACCEPTED
    );
    assert_eq!(mailer.sent_count(), 2);
    // A trusted account operation must reset the current revision without
    // mailing anyone, touching other accounts, or reviving earlier links.
    assert_eq!(
        send_link(&reopened_app, Some(&other)).await,
        StatusCode::ACCEPTED
    );
    let other_link = received_link(&mailer, OTHER_EMAIL);
    assert_eq!(
        confirm(&reopened_app, &other_link, Some(&other)).await,
        StatusCode::NO_CONTENT
    );
    let store = SqlEmailVerificationStore::new(reopened.clone(), Accounts);
    assert!(!store.mark_email_as_unverified(3).await.unwrap());
    assert!(store.mark_email_as_unverified(1).await.unwrap());
    assert_eq!(mailer.sent_count(), 3);
    assert_eq!(Accounts.verified(&reopened).await, [2]);
    drop(reopened_app);
    reopened.close().await;
    assert!(matches!(
        store.mark_email_as_unverified(1).await,
        Err(sqlx::Error::PoolClosed)
    ));

    let reopened = open().await;
    let reopened_app = app(&reopened, &jwt, &mailer);
    assert_eq!(Accounts.verified(&reopened).await, [2]);
    assert_eq!(
        confirm(&reopened_app, &current_link, Some(&actor)).await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        send_link(&reopened_app, Some(&actor)).await,
        StatusCode::ACCEPTED
    );
    let pending_link = received_link(&mailer, EMAIL);
    let store = SqlEmailVerificationStore::new(reopened.clone(), Accounts);
    let (reset, confirmation) = tokio::join!(
        store.mark_email_as_unverified(1),
        confirm(&reopened_app, &pending_link, Some(&actor)),
    );
    assert!(reset.unwrap());
    assert!(matches!(
        confirmation,
        StatusCode::NO_CONTENT | StatusCode::BAD_REQUEST
    ));
    assert_eq!(Accounts.verified(&reopened).await, [2]);
    assert_eq!(
        confirm(&reopened_app, &pending_link, Some(&actor)).await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        send_link(&reopened_app, Some(&actor)).await,
        StatusCode::ACCEPTED
    );
    let next_link = received_link(&mailer, EMAIL);
    assert_eq!(
        confirm(&reopened_app, &next_link, Some(&actor)).await,
        StatusCode::NO_CONTENT
    );
    for stale in [&old_link, &current_link, &pending_link] {
        assert_eq!(
            confirm(&reopened_app, stale, Some(&actor)).await,
            StatusCode::BAD_REQUEST
        );
    }
    assert_eq!(Accounts.verified(&reopened).await, [1, 2]);

    Accounts.update_email(&reopened, 1, NEW_EMAIL).await;
    assert_eq!(Accounts.verified(&reopened).await, [2]);
    assert_eq!(
        confirm(&reopened_app, &next_link, Some(&actor)).await,
        StatusCode::BAD_REQUEST
    );
    drop(reopened_app);
    reopened.close().await;
}

#[cfg(feature = "email-verification-sqlite")]
#[tokio::test]
async fn sqlite_account_email_verification_http() {
    use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool};
    use std::time::Duration;

    let path = std::env::temp_dir().join(format!("rf-email-verify-{}.sqlite3", Uuid::new_v4()));
    let options = SqliteConnectOptions::new()
        .filename(&path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .busy_timeout(Duration::from_secs(5));
    verify_workflow(|| async { SqlitePool::connect_with(options.clone()).await.unwrap() }).await;
    std::fs::remove_file(path).unwrap();
}

#[cfg(feature = "email-verification-postgres")]
#[tokio::test]
#[ignore = "requires PostgreSQL and RF_AUTH_TEST_POSTGRES_URL"]
async fn postgres_account_email_verification_http() {
    use sqlx::{postgres::PgConnectOptions, PgPool};

    let url =
        std::env::var("RF_AUTH_TEST_POSTGRES_URL").expect("provide a PostgreSQL test database");
    let options: PgConnectOptions = url.parse().unwrap();
    let admin = PgPool::connect_with(options.clone()).await.unwrap();
    let schema = format!("rf_email_verify_{}", Uuid::new_v4().simple());
    // The identifier consists only of the fixed prefix and a hexadecimal UUID.
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await
        .unwrap();
    let options = options.options([("search_path", schema.as_str())]);

    verify_workflow(|| async { PgPool::connect_with(options.clone()).await.unwrap() }).await;

    sqlx::query(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
}
