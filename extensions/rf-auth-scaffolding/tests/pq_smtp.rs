#![cfg(feature = "email")]

use rf_auth_scaffolding::{email::EmailService, AuthConfig};

#[test]
#[ignore = "requires a temporary loopback SMTP relay and its CA"]
fn authentication_mail_uses_only_pure_ml_kem() {
    let address: std::net::SocketAddr = std::env::var("RF_AUTH_TEST_SMTP_ADDR")
        .unwrap()
        .parse()
        .unwrap();
    assert!(address.ip().is_loopback());
    let pem = std::fs::read(std::env::var_os("RF_AUTH_TEST_SMTP_CA").unwrap()).unwrap();
    let config = AuthConfig {
        from_email: "sender@example.test".into(),
        ..AuthConfig::default()
    };
    let service = EmailService::new(
        config,
        address.ip().to_string(),
        "local-test".into(),
        "fixture-only".into(),
    )
    .with_smtp_port(address.port())
    .with_smtp_private_roots(&pem)
    .unwrap();
    let expected = std::env::var("RF_AUTH_TEST_SMTP_ACCEPTED").unwrap() == "true";
    let result = service.send_welcome("inbox@example.test", "Local fixture");
    if expected {
        result.unwrap();
    } else {
        assert!(result.is_err());
    }
}
