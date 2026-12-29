//! Run against the disposable loopback relays in scripts/test-smtp-tls.py.
use rf_mail::{facade::Mail, Encryption, SmtpConfig, SmtpMailer};

#[tokio::test]
#[ignore = "needs scripts/test-smtp-tls.py with temporary local certificates"]
async fn authenticated_facade_verifies_tls_and_starttls_before_submission() {
    let ca = std::fs::read(std::env::var_os("RF_TEST_RELAY_CA").unwrap()).unwrap();
    for (port, mode) in [
        ("RF_TEST_RELAY_TLS", Encryption::Tls),
        ("RF_TEST_RELAY_STARTTLS", Encryption::StartTls),
    ] {
        let config = SmtpConfig {
            host: "127.0.0.1".to_owned(),
            port: std::env::var(port).unwrap().parse().unwrap(),
            username: "local-test".to_owned(),
            password: "fixture-only".to_owned(),
            from_address: "sender@example.test".to_owned(),
            from_name: None,
        };
        let draft = || {
            Mail::to("inbox@example.test")
                .from(&config.from_address)
                .subject("Zürich")
                .text("Lokaler TLS-Test 🦀")
        };
        for asynchronous in [false, true] {
            let send = || async {
                if asynchronous {
                    draft().send_async().await
                } else {
                    draft().send()
                }
            };
            Mail::use_smtp_transport(SmtpMailer::with_encryption(config.clone(), mode).unwrap());
            assert!(
                send().await.is_err(),
                "unexpected trust in a private test CA"
            );
            Mail::use_smtp_transport(
                SmtpMailer::with_private_roots(config.clone(), mode, &ca).unwrap(),
            );
            assert!(send().await.is_err(), "accepted a mismatched host name");
            send()
                .await
                .expect("a valid certificate and a trusted private root should work");
            Mail::use_file_transport();
        }
    }
}
