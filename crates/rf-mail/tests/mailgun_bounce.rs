#![cfg(feature = "bounce-sql")]

use axum::{body::Bytes, extract::State, http::StatusCode, routing::post, Router};
use hmac::{Hmac, Mac};
use rf_mail::{
    bounce::{
        BounceDisposition, BounceStore, MailgunBounceHandler, SqlBounceStore, SuppressionMailer,
    },
    FileMailer, MailBuilder, MailError, Mailer,
};
use sea_orm::{Database, DatabaseConnection};
use serde_json::{json, Value};
use sha2::Sha256;
use std::{sync::Arc, time::Duration};
use tokio::net::TcpListener;

const TEST_SECRET: &[u8] = b"mailgun-local-fixture-not-a-real-key";

fn signed_event(token: &str, timestamp: i64, event: Value) -> Value {
    let timestamp = timestamp.to_string();
    let mut signer = Hmac::<Sha256>::new_from_slice(TEST_SECRET).unwrap();
    signer.update(timestamp.as_bytes());
    signer.update(token.as_bytes());
    json!({
        "signature": {
            "timestamp": timestamp,
            "token": token,
            "signature": hex::encode(signer.finalize().into_bytes()),
        },
        "event-data": event,
    })
}

fn failure(id: &str, recipient: &str, severity: &str) -> Value {
    json!({
        "id": id,
        "event": "failed",
        "timestamp": 1710000000.0,
        "recipient": recipient,
        "severity": severity,
        "reason": "bounce",
        "delivery-status": {"code": 550},
        "message": {"headers": {"message-id": "invoice@example.test"}},
    })
}

async fn hook(
    State(handler): State<Arc<MailgunBounceHandler>>,
    body: Bytes,
) -> (StatusCode, &'static str) {
    match handler.handle(&body).await {
        Ok(BounceDisposition::Recorded) => (StatusCode::OK, "recorded"),
        Ok(BounceDisposition::Duplicate) => (StatusCode::OK, "duplicate"),
        Ok(BounceDisposition::Ignored) => (StatusCode::OK, "ignored"),
        Err(error) => (
            StatusCode::from_u16(error.mailgun_status()).unwrap(),
            "not accepted",
        ),
    }
}

async fn webhook_flow(database: &DatabaseConnection, account: &str) {
    let database_store = Arc::new(
        SqlBounceStore::migrate(database.clone(), account)
            .await
            .unwrap(),
    );
    let handler = Arc::new(
        MailgunBounceHandler::new(
            TEST_SECRET,
            Duration::from_secs(8 * 60 * 60),
            database_store.clone(),
        )
        .unwrap(),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new()
                .route("/hooks/mailgun", post(hook))
                .with_state(handler),
        )
        .await
        .unwrap();
    });
    let url = format!("http://{address}/hooks/mailgun");
    let client = reqwest::Client::new();
    let now = jiff::Timestamp::now().as_second();
    let hard = failure("event-a", "hard@Example.test", "permanent");
    let payload = signed_event("local-token-1", now, hard.clone());

    let post = |body: Value| client.post(&url).json(&body).send();
    let mut forged = payload.clone();
    forged["signature"]["signature"] = Value::String("00".repeat(32));
    assert_eq!(
        post(forged).await.unwrap().status(),
        StatusCode::NOT_ACCEPTABLE
    );
    let old = signed_event("local-token-old", now - 9 * 60 * 60, hard.clone());
    assert_eq!(
        post(old).await.unwrap().status(),
        StatusCode::NOT_ACCEPTABLE
    );
    assert!(!database_store
        .is_suppressed("hard@example.test")
        .await
        .unwrap());

    // Independent HTTP requests may race; only one can record the event.
    let (first, second) = tokio::join!(post(payload.clone()), post(payload.clone()));
    let mut observed = Vec::new();
    for response in [first.unwrap(), second.unwrap()] {
        assert_eq!(response.status(), StatusCode::OK);
        observed.push(response.text().await.unwrap());
    }
    observed.sort_unstable();
    assert_eq!(observed, ["duplicate", "recorded"]);
    let duplicate = signed_event("local-token-2", now, hard.clone());
    assert_eq!(
        post(duplicate).await.unwrap().text().await.unwrap(),
        "duplicate"
    );

    // Mailgun signs the timestamp and token. After a valid use, changing the
    // payload while reusing that signature cannot affect suppression state.
    let mut replay = payload;
    replay["event-data"]["recipient"] = json!("unrelated@example.test");
    assert_eq!(
        post(replay).await.unwrap().status(),
        StatusCode::NOT_ACCEPTABLE
    );
    assert!(!database_store
        .is_suppressed("unrelated@example.test")
        .await
        .unwrap());
    let soft = signed_event(
        "local-token-3",
        now,
        failure("event-b", "soft@example.test", "temporary"),
    );
    assert_eq!(post(soft).await.unwrap().text().await.unwrap(), "recorded");
    assert!(!database_store
        .is_suppressed("soft@example.test")
        .await
        .unwrap());

    task.abort();
    let restarted_store = Arc::new(
        SqlBounceStore::migrate(database.clone(), account)
            .await
            .unwrap(),
    );
    assert!(restarted_store
        .is_suppressed("hard@EXAMPLE.TEST")
        .await
        .unwrap());
    let another = SqlBounceStore::migrate(database.clone(), format!("{account}-other"))
        .await
        .unwrap();
    assert!(!another.is_suppressed("hard@EXAMPLE.TEST").await.unwrap());

    let destination = tempfile::tempdir().unwrap();
    let mailer =
        SuppressionMailer::new(FileMailer::new(destination.path()), restarted_store.clone());
    let make_mail = |recipient: &str| {
        MailBuilder::new()
            .from("billing@example.test")
            .to(recipient)
            .subject("Payment receipt")
            .text("Body")
            .build()
            .unwrap()
    };
    assert!(matches!(
        mailer.send(make_mail("hard@example.test")).await,
        Err(MailError::RecipientsSuppressed)
    ));
    assert_eq!(std::fs::read_dir(destination.path()).unwrap().count(), 0);
    mailer.send(make_mail("soft@example.test")).await.unwrap();

    #[cfg(feature = "queue")]
    {
        use rf_mail::MailQueue;
        use rf_queue::{MemoryQueue, Queue};
        let queue: Arc<dyn Queue> = Arc::new(MemoryQueue::new());
        let worker = MailQueue::new(queue.clone(), Arc::new(mailer));
        worker.push(make_mail("hard@example.test")).await.unwrap();
        let report = worker.process_report().await.unwrap();
        assert_eq!(report.dead_lettered, 1);
        assert_eq!(report.delivered, 0);
        assert_eq!(queue.failed().await.unwrap()[0].attempts, 1);
    }

    let mailer =
        SuppressionMailer::new(FileMailer::new(destination.path()), restarted_store.clone());
    assert!(restarted_store
        .clear_suppression("hard@example.test")
        .await
        .unwrap());
    mailer.send(make_mail("hard@example.test")).await.unwrap();
    let sent: Vec<_> = std::fs::read_dir(destination.path())
        .unwrap()
        .map(|file| std::fs::read_to_string(file.unwrap().path()).unwrap())
        .collect();
    assert_eq!(sent.len(), 2);
    assert!(sent
        .iter()
        .any(|message| message.contains("hard@example.test")));
    assert!(sent
        .iter()
        .any(|message| message.contains("soft@example.test")));
}

#[tokio::test]
async fn mailgun_http_bounces_are_deduplicated_and_gate_real_delivery() {
    let directory = tempfile::tempdir().unwrap();
    let options = sea_orm::sqlx::sqlite::SqliteConnectOptions::new()
        .filename(directory.path().join("bounce-fixture.sqlite"))
        .create_if_missing(true);
    let pool = sea_orm::sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(2)
        .connect_with(options)
        .await
        .unwrap();
    let database = sea_orm::SqlxSqliteConnector::from_sqlx_sqlite_pool(pool);
    webhook_flow(&database, "local-sqlite").await;
    database.close().await.unwrap();
}

#[tokio::test]
#[ignore = "requires RF_MAIL_TEST_POSTGRES_URL for an isolated PostgreSQL instance"]
async fn mailgun_bounces_are_durable_and_account_scoped_in_postgres() {
    let url = std::env::var("RF_MAIL_TEST_POSTGRES_URL").unwrap();
    let database = Database::connect(url).await.unwrap();
    let account = format!("local-postgres-{}", uuid::Uuid::new_v4());
    webhook_flow(&database, &account).await;
    // This test owns the service database, but leaves schema migrations installed.
    database.close().await.unwrap();
}
