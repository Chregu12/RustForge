use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
use rf_http_client::{Http, ProxyMode, RetryConfig, TlsKeyExchange, TransportOptions};
use rf_tls::rustls::{
    self, crypto::aws_lc_rs, pki_types::PrivatePkcs8KeyDer, NamedGroup, ServerConfig,
};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

#[tokio::test]
async fn facade_requires_pure_key_exchange_and_an_authenticated_tls_peer() {
    // An embedding app might already have installed the upstream provider.
    // The facade still uses its own explicit pure configuration.
    aws_lc_rs::default_provider().install_default().unwrap();
    let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = CertifiedIssuer::self_signed(ca, KeyPair::generate().unwrap()).unwrap();
    let key = KeyPair::generate().unwrap();
    let cert = CertificateParams::new(vec!["127.0.0.1".to_owned()])
        .unwrap()
        .signed_by(&key, &ca)
        .unwrap();
    let key = PrivatePkcs8KeyDer::from(key.serialize_der());

    for (policy, group, trusted, expected) in [
        (
            TlsKeyExchange::default(),
            aws_lc_rs::kx_group::MLKEM768,
            true,
            Some(NamedGroup::MLKEM768),
        ),
        (
            TlsKeyExchange::PureMlKem1024,
            aws_lc_rs::kx_group::MLKEM1024,
            true,
            Some(NamedGroup::MLKEM1024),
        ),
        (
            TlsKeyExchange::default(),
            aws_lc_rs::kx_group::X25519MLKEM768,
            true,
            None,
        ),
        (
            TlsKeyExchange::default(),
            aws_lc_rs::kx_group::X25519,
            true,
            None,
        ),
        (
            TlsKeyExchange::default(),
            aws_lc_rs::kx_group::MLKEM768,
            false,
            None,
        ),
    ] {
        let mut provider = aws_lc_rs::default_provider();
        provider.kx_groups = vec![group];
        let config = ServerConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert.der().clone()], key.clone_key().into())
            .unwrap();
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let worker = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let stream = TlsAcceptor::from(Arc::new(config)).accept(stream).await;
            if let Some(expected) = expected {
                let mut stream = stream.unwrap();
                assert_eq!(
                    stream
                        .get_ref()
                        .1
                        .negotiated_key_exchange_group()
                        .unwrap()
                        .name(),
                    expected
                );
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(stream.read_u8().await.unwrap());
                }
                assert!(request.starts_with(b"GET /fixture HTTP/1.1\r\n"));
                stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                    .await
                    .unwrap();
                stream.shutdown().await.unwrap();
            } else {
                assert!(stream.is_err());
            }
        });

        let mut options = TransportOptions::new();
        options.proxy = ProxyMode::Direct;
        options.key_exchange = policy;
        if trusted {
            options.use_custom_roots_only();
            options
                .add_root_certificates_pem(ca.pem().as_bytes())
                .unwrap();
        }
        let client = Http::builder()
            .with_options(options)
            .retry_config(RetryConfig::new(0))
            .build()
            .unwrap();
        let result = Http::with_client(client, async {
            Http::get(format!("https://{addr}/fixture")).send().await
        })
        .await;
        if expected.is_some() {
            assert_eq!(result.unwrap().text().await.unwrap(), "ok");
        } else {
            assert!(result.is_err());
        }
        worker.await.unwrap();
    }
}
