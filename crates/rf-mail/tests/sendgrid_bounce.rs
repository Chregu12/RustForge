#![cfg(all(feature = "sendgrid-bounce", feature = "bounce-sql"))]

use axum::{
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::post,
    Json, Router,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use rf_mail::bounce::{BounceStore, SendGridBounceHandler, SqlBounceStore};
use serde_json::{json, Value};
use std::{
    io::Write,
    path::Path,
    process::{Command, Stdio},
    sync::Arc,
    time::Duration,
};
use tokio::net::TcpListener;

const TIMESTAMP: &str = "x-twilio-email-event-webhook-timestamp";
const SIGNATURE: &str = "x-twilio-email-event-webhook-signature";

async fn hook(
    State(handler): State<Arc<SendGridBounceHandler>>,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, Json<Value>) {
    let get = |key| {
        headers
            .get(key)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
    };
    match handler.handle(get(TIMESTAMP), get(SIGNATURE), &body).await {
        Ok(report) => (
            StatusCode::OK,
            Json(json!({
                "recorded": report.recorded, "duplicate": report.duplicate, "ignored": report.ignored,
            })),
        ),
        Err(error) => (
            StatusCode::from_u16(error.sendgrid_status()).unwrap(),
            Json(json!({})),
        ),
    }
}

fn sign(key: &Path, seconds: &str, body: &[u8]) -> String {
    let mut openssl = Command::new("openssl")
        .args(["dgst", "-sha256", "-sign"])
        .arg(key)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = openssl.stdin.take().unwrap();
    stdin.write_all(seconds.as_bytes()).unwrap();
    stdin.write_all(body).unwrap();
    drop(stdin);
    let output = openssl.wait_with_output().unwrap();
    assert!(output.status.success());
    STANDARD.encode(output.stdout)
}

#[tokio::test]
#[ignore = "requires an OpenSSL CLI for independent SendGrid-format signatures"]
async fn sendgrid_signed_batches_deduplicate_and_suppress_permanent_failures() {
    let temp = tempfile::tempdir().unwrap();
    let key = temp.path().join("fixture.key");
    assert!(Command::new("openssl")
        .args([
            "genpkey",
            "-algorithm",
            "EC",
            "-pkeyopt",
            "ec_paramgen_curve:prime256v1",
            "-out"
        ])
        .arg(&key)
        .status()
        .unwrap()
        .success());
    let public = Command::new("openssl")
        .args(["pkey", "-pubout", "-outform", "DER", "-in"])
        .arg(&key)
        .output()
        .unwrap();
    assert!(public.status.success());

    let database = sea_orm::Database::connect("sqlite::memory:").await.unwrap();
    let store = Arc::new(
        SqlBounceStore::migrate(database.clone(), "fixture-sendgrid")
            .await
            .unwrap(),
    );
    let handler = Arc::new(
        SendGridBounceHandler::new(
            &STANDARD.encode(public.stdout),
            Duration::from_secs(3 * 86_400),
            store.clone(),
        )
        .unwrap(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/events", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new()
                .route("/events", post(hook))
                .with_state(handler),
        )
        .await
        .unwrap();
    });

    let now = jiff::Timestamp::now().as_second();
    let event = |id, kind, subkind, email| {
        json!({
            "sg_event_id": id, "sg_message_id": "fixture-message", "event": kind, "type": subkind,
            "email": email, "timestamp": now, "status": "550"
        })
    };
    let events = json!([
        event("hard", "bounce", "bounce", "hard@EXAMPLE.TEST"),
        event("soft", "bounce", "blocked", "soft@EXAMPLE.TEST"),
        event("spam", "spamreport", "", "spam@example.test"),
        event("opens", "open", "", "normal@example.test"),
    ]);
    let body = serde_json::to_vec_pretty(&events).unwrap();
    let timestamp = now.to_string();
    let signature = sign(&key, &timestamp, &body);
    let client = reqwest::Client::new();
    let post = |body: Vec<u8>, timestamp: String, signature: String| {
        client
            .post(&url)
            .header(TIMESTAMP, timestamp)
            .header(SIGNATURE, signature)
            .body(body)
            .send()
    };
    let compact = serde_json::to_vec(&events).unwrap();
    assert_eq!(
        post(compact, timestamp.clone(), signature.clone())
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED,
    );
    assert!(!store.is_suppressed("hard@example.test").await.unwrap());
    let first = post(body.clone(), timestamp.clone(), signature.clone())
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(
        first.json::<Value>().await.unwrap(),
        json!({"recorded":3,"duplicate":0,"ignored":1})
    );
    let retry = post(body, timestamp.clone(), signature).await.unwrap();
    assert_eq!(
        retry.json::<Value>().await.unwrap(),
        json!({"recorded":0,"duplicate":3,"ignored":1})
    );

    let conflict = serde_json::to_vec(&json!([event(
        "hard",
        "bounce",
        "bounce",
        "different@example.test"
    )]))
    .unwrap();
    let signature = sign(&key, &timestamp, &conflict);
    assert_eq!(
        post(conflict, timestamp, signature).await.unwrap().status(),
        StatusCode::CONFLICT
    );
    server.abort();

    let restarted = SqlBounceStore::migrate(database, "fixture-sendgrid")
        .await
        .unwrap();
    assert!(restarted.is_suppressed("hard@example.test").await.unwrap());
    assert!(restarted.is_suppressed("spam@example.test").await.unwrap());
    assert!(!restarted.is_suppressed("soft@example.test").await.unwrap());
    assert!(!restarted
        .is_suppressed("different@example.test")
        .await
        .unwrap());
}
