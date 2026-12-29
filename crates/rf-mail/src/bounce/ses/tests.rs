use super::*;
use crate::bounce::SqlBounceStore;
use axum::{
    body::Bytes,
    extract::State,
    http::{header, StatusCode},
    routing::{get, post},
    Router,
};
use serde_json::{json, Value};
use std::{
    io::Write,
    path::Path,
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
};
use tokio::net::TcpListener;

const TOPIC: &str = "arn:aws:sns:us-east-1:012345678901:ses-feedback";
const HOST: &str = "sns.us-east-1.amazonaws.com";
const CERT: &str = "/SimpleNotificationService-0123456789abcdef.pem";

fn command(directory: &Path, args: &[&str]) {
    let output = Command::new(openssl())
        .current_dir(directory)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn openssl() -> std::ffi::OsString {
    std::env::var_os("RF_TEST_OPENSSL").unwrap_or_else(|| "openssl".into())
}

fn fixture_certificates(directory: &Path) -> (Vec<u8>, Vec<u8>) {
    command(
        directory,
        &[
            "req",
            "-new",
            "-x509",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-days",
            "2",
            "-subj",
            "/CN=RustForge SNS signing fixture CA",
            "-keyout",
            "ca.key",
            "-out",
            "ca.pem",
            "-addext",
            "basicConstraints=critical,CA:TRUE",
            "-addext",
            "keyUsage=critical,keyCertSign",
        ],
    );
    command(
        directory,
        &[
            "req",
            "-new",
            "-newkey",
            "rsa:2048",
            "-nodes",
            "-subj",
            "/CN=SNS test signer",
            "-keyout",
            "signer.key",
            "-out",
            "signer.csr",
        ],
    );
    std::fs::write(
        directory.join("extensions.cfg"),
        format!(
            "basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\nsubjectAltName=DNS:{HOST}\n"
        ),
    ).unwrap();
    command(
        directory,
        &[
            "x509",
            "-req",
            "-in",
            "signer.csr",
            "-CA",
            "ca.pem",
            "-CAkey",
            "ca.key",
            "-set_serial",
            "1",
            "-extfile",
            "extensions.cfg",
            "-days",
            "2",
            "-out",
            "signer.pem",
        ],
    );
    (
        std::fs::read(directory.join("ca.pem")).unwrap(),
        std::fs::read(directory.join("signer.pem")).unwrap(),
    )
}

fn sign(directory: &Path, payload: &mut Value) {
    let field = |key| payload[key].as_str().unwrap();
    // AWS SNS stores their actual line breaks in Message and Subject after JSON decoding.
    let mut canonical = format!(
        "Message\n{}\nMessageId\n{}\n",
        field("Message"),
        field("MessageId")
    );
    if let Some(subject) = payload.get("Subject").and_then(Value::as_str) {
        canonical.push_str(&format!("Subject\n{subject}\n"));
    }
    if payload["Type"] != "Notification" {
        canonical.push_str(&format!("SubscribeURL\n{}\n", field("SubscribeURL")));
    }
    canonical.push_str(&format!("jiff::Timestamp\n{}\n", field("Timestamp")));
    if payload["Type"] != "Notification" {
        canonical.push_str(&format!("Token\n{}\n", field("Token")));
    }
    canonical.push_str(&format!(
        "TopicArn\n{}\nType\n{}\n",
        field("TopicArn"),
        field("Type")
    ));
    let mut child = Command::new(openssl())
        .current_dir(directory)
        .args(["dgst", "-sha256", "-sign", "signer.key"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(canonical.as_bytes())
        .unwrap();
    let signed = child.wait_with_output().unwrap();
    assert!(signed.status.success());
    payload["Signature"] = STANDARD.encode(signed.stdout).into();
}

struct Proxy {
    process: Child,
    endpoint: String,
    roots: RootCertStore,
}

impl Drop for Proxy {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

impl Proxy {
    async fn launch(directory: &Path, target: &str, group: &str) -> Self {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let ca = directory.join(format!("{group}.pem"));
        let fixture = std::env::var_os("RF_TLS_FIXTURE_BIN")
            .expect("set RF_TLS_FIXTURE_BIN from the rf-tls loopback_proxy test build");
        let process = Command::new(fixture)
            .args(["--ignored", "--exact", "run_loopback_proxy", "--nocapture"])
            .env("RF_TLS_FIXTURE_LISTEN", port.to_string())
            .env("RF_TLS_FIXTURE_TARGET", target)
            .env("RF_TLS_FIXTURE_GROUP", group)
            .env("RF_TLS_FIXTURE_CA", &ca)
            .spawn()
            .unwrap();
        let mut proxy = Self {
            process,
            endpoint: format!("https://{port}/"),
            roots: RootCertStore::empty(),
        };
        for _ in 0..100 {
            assert!(
                proxy.process.try_wait().unwrap().is_none(),
                "TLS proxy failed"
            );
            if let Ok(pem) = std::fs::read(&ca) {
                if let Ok(roots) = rf_tls::roots_from_pem(&pem) {
                    proxy.roots = roots;
                    return proxy;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("TLS proxy did not publish a certificate");
    }
}

async fn receive(
    State(handler): State<Arc<SesBounceHandler>>,
    body: Bytes,
) -> (StatusCode, String) {
    match handler.handle(&body).await {
        Ok(SesBounceReport {
            recorded,
            duplicate,
            ignored,
        }) => (StatusCode::OK, format!("{recorded}:{duplicate}:{ignored}")),
        Err(error) => (
            StatusCode::from_u16(error.sns_status()).unwrap(),
            error.to_string(),
        ),
    }
}

fn make_handler(
    store: Arc<SqlBounceStore>,
    proxy: &Proxy,
    signing_roots: RootCertStore,
) -> SesBounceHandler {
    let mut handler = SesBounceHandler::build(
        TOPIC.into(),
        Duration::from_secs(86_400),
        store,
        Some(reqwest::Url::parse(&proxy.endpoint).unwrap()),
        proxy.roots.clone(),
    )
    .unwrap();
    handler.certificates.signing_roots = signing_roots;
    handler
}

#[tokio::test]
#[ignore = "requires local OpenSSL CLI and RF_TLS_FIXTURE_BIN"]
async fn sns_ses_signed_batches_fetch_with_pure_ml_kem_and_persist() {
    let directory = tempfile::tempdir().unwrap();
    let (signing_ca, signing_leaf) = fixture_certificates(directory.path());
    let signing_roots = rf_tls::roots_from_pem(&signing_ca).unwrap();
    let certificate_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let certificate_addr = certificate_listener.local_addr().unwrap().to_string();
    let requests = Arc::new(AtomicUsize::new(0));
    let count = requests.clone();
    let certificate_server = tokio::spawn(async move {
        let serve = get(move || {
            let pem = signing_leaf.clone();
            let count = count.clone();
            async move {
                count.fetch_add(1, Ordering::Relaxed);
                ([(header::CONTENT_TYPE, "application/x-pem-file")], pem)
            }
        });
        axum::serve(certificate_listener, Router::new().route(CERT, serve))
            .await
            .unwrap();
    });

    let proxy = Proxy::launch(directory.path(), &certificate_addr, "MLKEM768").await;
    let database = sea_orm::Database::connect("sqlite::memory:").await.unwrap();
    let store = Arc::new(
        SqlBounceStore::migrate(database, "fixture-ses")
            .await
            .unwrap(),
    );
    let handler = Arc::new(make_handler(store.clone(), &proxy, signing_roots.clone()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ingress = format!("http://{}/events", listener.local_addr().unwrap());
    let ingress_server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new()
                .route("/events", post(receive))
                .with_state(handler),
        )
        .await
        .unwrap();
    });
    let client = rf_tls::http_client_builder()
        .unwrap()
        .no_proxy()
        .build()
        .unwrap();
    let timestamp = jiff::Timestamp::now().to_string();
    let payload = |event: Value| {
        json!({
            "Type": "Notification", "Message": serde_json::to_string_pretty(&event).unwrap(),
            "Subject": "SES fixture with a newline\nfor JSON decoding",
            "TopicArn": TOPIC, "Timestamp": timestamp, "MessageId": uuid::Uuid::new_v4().to_string(),
            "SigningCertURL": format!("https://{HOST}{CERT}"), "SignatureVersion": "2",
        })
    };
    let mut bounce = payload(json!({
        "notificationType": "Bounce", "mail": { "messageId": "original-ses-message" },
        "bounce": {
            "bounceType": "Permanent", "bounceSubType": "General",
            "feedbackId": "fixture-bounce-id", "timestamp": timestamp,
            "bouncedRecipients": [
                { "emailAddress": "one@example.test", "status": "5.1.1" },
                { "emailAddress": "two@example.test" },
                { "emailAddress": "two@example.test" },
            ],
        },
    }));
    sign(directory.path(), &mut bounce);

    let post_event = |body: Value| {
        let request = client
            .post(&ingress)
            .body(body.to_string())
            .header("content-type", "text/plain");
        async move {
            let response = request.send().await.unwrap();
            (response.status(), response.text().await.unwrap())
        }
    };

    let mut untrusted_url = bounce.clone();
    untrusted_url["SigningCertURL"] = format!("https://{HOST}.invalid{CERT}").into();
    assert_eq!(post_event(untrusted_url).await.0, StatusCode::FORBIDDEN);
    let mut wrong_topic = bounce.clone();
    wrong_topic["TopicArn"] = TOPIC.replace("ses-feedback", "other-topic").into();
    assert_eq!(post_event(wrong_topic).await.0, StatusCode::FORBIDDEN);
    let mut unsigned_change = bounce.clone();
    unsigned_change["SignatureVersion"] = "1".into();
    assert_eq!(post_event(unsigned_change).await.0, StatusCode::FORBIDDEN);
    assert_eq!(requests.load(Ordering::Relaxed), 0);

    assert_eq!(
        post_event(bounce.clone()).await,
        (StatusCode::OK, "2:0:0".into())
    );
    assert_eq!(
        post_event(bounce.clone()).await,
        (StatusCode::OK, "0:2:0".into())
    );
    assert!(store.is_suppressed("one@example.test").await.unwrap());
    assert!(store.is_suppressed("two@example.test").await.unwrap());
    assert_eq!(requests.load(Ordering::Relaxed), 1);

    let mut tampered = bounce.clone();
    tampered["Message"] = tampered["Message"]
        .as_str()
        .unwrap()
        .replace("one@", "three@")
        .into();
    assert_eq!(post_event(tampered).await.0, StatusCode::FORBIDDEN);
    assert!(!store.is_suppressed("three@example.test").await.unwrap());

    let mut complaint = payload(json!({
        "eventType": "Complaint", "mail": { "messageId": "original-ses-message-2" },
        "complaint": {
            "complaintFeedbackType": "abuse", "feedbackId": "fixture-complaint-id",
            "timestamp": timestamp, "complainedRecipients": [ { "emailAddress": "four@example.test" } ],
        },
    }));
    sign(directory.path(), &mut complaint);
    assert_eq!(
        post_event(complaint).await,
        (StatusCode::OK, "1:0:0".into())
    );
    assert!(store.is_suppressed("four@example.test").await.unwrap());

    let mut confirmation = json!({
        "Type": "SubscriptionConfirmation", "Message": "Control fixture",
        "TopicArn": TOPIC, "Timestamp": timestamp, "MessageId": uuid::Uuid::new_v4().to_string(),
        "SigningCertURL": format!("https://{HOST}{CERT}"), "SignatureVersion": "2",
        "SubscribeURL": format!("http://{certificate_addr}{CERT}"), "Token": "fixture-token",
    });
    sign(directory.path(), &mut confirmation);
    assert_eq!(
        post_event(confirmation).await,
        (StatusCode::OK, "0:0:1".into())
    );
    assert_eq!(requests.load(Ordering::Relaxed), 1);

    assert!(matches!(
        make_handler(store.clone(), &proxy, rf_tls::webpki_roots())
            .handle(bounce.to_string().as_bytes())
            .await,
        Err(BounceError::Authentication)
    ));
    assert_eq!(requests.load(Ordering::Relaxed), 2);
    for group in ["X25519", "X25519MLKEM768"] {
        let negative = Proxy::launch(directory.path(), &certificate_addr, group).await;
        let handler = make_handler(store.clone(), &negative, signing_roots.clone());
        assert!(matches!(
            handler.handle(bounce.to_string().as_bytes()).await,
            Err(BounceError::Storage)
        ));
    }
    assert_eq!(requests.load(Ordering::Relaxed), 2);
    ingress_server.abort();
    certificate_server.abort();
}

#[test]
fn sns_certificate_url_requires_the_exact_regional_host_and_filename() {
    assert_eq!(regional_host(TOPIC).as_deref(), Some(HOST));
    assert_eq!(
        regional_host("arn:aws-cn:sns:cn-north-1:012345678901:feedback").as_deref(),
        Some("sns.cn-north-1.amazonaws.com.cn")
    );
    assert!(regional_host("arn:aws:sns:us-east-1.test:012345678901:feedback").is_none());
    assert!(certificate_url(HOST, &format!("https://{HOST}{CERT}")).is_ok());
    for url in [
        format!("http://{HOST}{CERT}"),
        format!("https://{HOST}:443{CERT}"),
        format!("https://{HOST}:444{CERT}"),
        format!("https://{HOST}.example.test{CERT}"),
        format!("https://user@{HOST}{CERT}"),
        format!("https://{HOST}{CERT}?x=1"),
        format!("https://{HOST}{CERT}#fragment"),
        format!("https://{HOST}/x/..{CERT}"),
        format!("https://{HOST}/user-files/report.pem"),
    ] {
        assert!(certificate_url(HOST, &url).is_err(), "{url}");
    }
}
