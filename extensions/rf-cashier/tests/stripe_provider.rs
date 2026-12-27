#[test]
fn stripe_configuration_uses_the_framework_process_provider() {
    let config = rf_cashier::CashierConfig::new("sk_test_fixture", "pk_test_fixture");
    config.try_stripe_client().unwrap();
    let provider = rf_tls::rustls::crypto::CryptoProvider::get_default().unwrap();
    assert_eq!(provider.kx_groups.len(), 1);
    assert_eq!(
        provider.kx_groups[0].name(),
        rf_tls::rustls::NamedGroup::MLKEM768
    );
    assert!(provider
        .cipher_suites
        .iter()
        .all(|suite| suite.version() == &rf_tls::rustls::version::TLS13));
}
