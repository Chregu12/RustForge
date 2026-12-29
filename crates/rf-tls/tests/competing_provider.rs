#[test]
fn process_installation_fails_when_an_independent_provider_is_already_installed() {
    rf_tls::rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .unwrap();
    assert!(matches!(
        rf_tls::install_default_provider(),
        Err(rf_tls::Error::ProviderAlreadyInstalled)
    ));
}
