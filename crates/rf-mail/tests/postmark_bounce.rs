#![cfg(all(feature = "postmark", feature = "bounce-sql"))]

use axum::{
    body::Bytes,
    extract::State,
    http::{header::AUTHORIZATION, HeaderMap, StatusCode},
    routing::post,
    Router,
};
use rf_mail::{
    bounce::{
        BounceDisposition, BounceStore, PostmarkBounceHandler, SqlBounceStore, SuppressionMailer,
    },
    FileMailer, MailBuilder, MailError, Mailer,
};
use serde_json::{json, Value};
use std::{sync::Arc, time::Duration};
use tokio::net::TcpListener;

const USER: &str = "fixture-user";
const PASSWORD: &str = "fixture:password";
const SERVER: u64 = 12;
const STREAM: &str = "outbound";

async fn hook(
    State(handler): State<Arc<PostmarkBounceHandler>>,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, &'static str) {
    let authorization = headers
        .get(AUTHORIZATION)
        .and_then(|header| header.to_str().ok());
    match handler.handle(authorization, &body).await {
        Ok(BounceDisposition::Recorded) => (StatusCode::OK, "recorded"),
        Ok(BounceDisposition::Duplicate) => (StatusCode::OK, "duplicate"),
        Ok(BounceDisposition::Ignored) => (StatusCode::OK, "ignored"),
        Err(error) => (
            StatusCode::from_u16(error.postmark_status()).unwrap(),
            "rejected",
        ),
    }
}

fn event(id: u64, target: &str, record: &str, code: u32) -> Value {
    json!({
        "RecordType": record,
        "MessageStream": STREAM,
        "ID": id,
        "TypeCode": code,
        "MessageID": "fixture-message",
        "ServerID": SERVER,
        "Email": target,
        "BouncedAt": jiff::Timestamp::now().to_string(),
        "Content": "this fixture body must not be persisted",
        "Inactive": true,
    })
}

#[tokio::test]
async fn postmark_http_handles_retries_and_suppresses_hard_bounces_and_complaints() {
    let directory = tempfile::tempdir().unwrap();
    let options = sea_orm::sqlx::sqlite::SqliteConnectOptions::new()
        .filename(directory.path().join("postmark.sqlite"))
        .create_if_missing(true);
    let pool = sea_orm::sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(2)
        .connect_with(options)
        .await
        .unwrap();
    let database = sea_orm::SqlxSqliteConnector::from_sqlx_sqlite_pool(pool);
    let store = Arc::new(
        SqlBounceStore::migrate(database.clone(), "local-postmark")
            .await
            .unwrap(),
    );
    let handler = Arc::new(
        PostmarkBounceHandler::new(
            SERVER,
            STREAM,
            USER,
            PASSWORD,
            Duration::from_secs(3 * 86_400),
            store.clone(),
        )
        .unwrap(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/bounces", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new()
                .route("/bounces", post(hook))
                .with_state(handler),
        )
        .await
        .unwrap();
    });
    let client = reqwest::Client::new();
    let post = |body: Value| {
        client
            .post(&url)
            .basic_auth(USER, Some(PASSWORD))
            .json(&body)
            .send()
    };

    let hard = event(100, "hard@Example.test", "Bounce", 1);
    let wrong = client
        .post(&url)
        .basic_auth(USER, Some("wrong-fixture"))
        .json(&hard)
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
    let mut wrong_server = hard.clone();
    wrong_server["ServerID"] = json!(SERVER + 1);
    assert_eq!(
        post(wrong_server).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    assert!(!store.is_suppressed("hard@example.test").await.unwrap());

    let (a, b) = tokio::join!(post(hard.clone()), post(hard.clone()));
    let mut dispositions = [
        a.unwrap().text().await.unwrap(),
        b.unwrap().text().await.unwrap(),
    ];
    dispositions.sort_unstable();
    assert_eq!(dispositions, ["duplicate", "recorded"]);
    let mut conflict = hard;
    conflict["Email"] = json!("forged@example.test");
    assert_eq!(post(conflict).await.unwrap().status(), StatusCode::CONFLICT);

    let complaint = event(101, "spam@example.test", "SpamComplaint", 100_001);
    assert_eq!(
        post(complaint).await.unwrap().text().await.unwrap(),
        "recorded"
    );
    let soft = event(102, "soft@example.test", "Bounce", 4096);
    assert_eq!(post(soft).await.unwrap().text().await.unwrap(), "recorded");

    server.abort();
    let store = Arc::new(
        SqlBounceStore::migrate(database, "local-postmark")
            .await
            .unwrap(),
    );
    assert!(store.is_suppressed("hard@EXAMPLE.TEST").await.unwrap());
    assert!(store.is_suppressed("spam@example.test").await.unwrap());
    assert!(!store.is_suppressed("soft@example.test").await.unwrap());
    assert!(!store.is_suppressed("forged@example.test").await.unwrap());

    let output = tempfile::tempdir().unwrap();
    let mailer = SuppressionMailer::new(FileMailer::new(output.path()), store);
    let message = |recipient| {
        MailBuilder::new()
            .from("billing@example.test")
            .to(recipient)
            .subject("Invoice")
            .text("fixture")
            .build()
            .unwrap()
    };
    assert!(matches!(
        mailer.send(message("spam@example.test")).await,
        Err(MailError::RecipientsSuppressed)
    ));
    mailer.send(message("soft@example.test")).await.unwrap();
    assert_eq!(std::fs::read_dir(output.path()).unwrap().count(), 1);
}
