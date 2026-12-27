use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
use rf_tls::rustls::{
    self,
    crypto::{aws_lc_rs, SupportedKxGroup},
    pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName},
    NamedGroup, ProtocolVersion, RootCertStore, ServerConfig, SupportedProtocolVersion,
};
use rf_tls::{client_config, pure_crypto_provider, TlsKeyExchange};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{TlsAcceptor, TlsConnector};

struct Certificates {
    authority: CertificateDer<'static>,
    server_cert: CertificateDer<'static>,
    server_key: PrivatePkcs8KeyDer<'static>,
    server_cert_pem: String,
    server_key_pem: String,
}

fn certificates() -> Certificates {
    let mut authority = CertificateParams::new(Vec::<String>::new()).unwrap();
    authority.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let authority = CertifiedIssuer::self_signed(authority, KeyPair::generate().unwrap()).unwrap();
    let key = KeyPair::generate().unwrap();
    let cert = CertificateParams::new(vec!["fixture.test".to_owned()])
        .unwrap()
        .signed_by(&key, &authority)
        .unwrap();
    Certificates {
        authority: authority.der().clone(),
        server_cert: cert.der().clone(),
        server_key: PrivatePkcs8KeyDer::from(key.serialize_der()),
        server_cert_pem: cert.pem(),
        server_key_pem: key.serialize_pem(),
    }
}

fn peer(
    certs: &Certificates,
    group: &'static dyn SupportedKxGroup,
    version: &'static SupportedProtocolVersion,
) -> ServerConfig {
    let mut provider = aws_lc_rs::default_provider();
    provider.kx_groups = vec![group];
    ServerConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[version])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![certs.server_cert.clone()],
            certs.server_key.clone_key().into(),
        )
        .unwrap()
}

async fn round_trip(
    client: rustls::ClientConfig,
    server: ServerConfig,
    host: &str,
    expected: Option<NamedGroup>,
) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let result = TlsAcceptor::from(Arc::new(server)).accept(socket).await;
        if let Some(group) = expected {
            let mut stream = result.unwrap();
            assert_eq!(
                stream
                    .get_ref()
                    .1
                    .negotiated_key_exchange_group()
                    .unwrap()
                    .name(),
                group
            );
            let mut bytes = [0; 4];
            stream.read_exact(&mut bytes).await.unwrap();
            assert_eq!(&bytes, b"ping");
            stream.write_all(b"pong").await.unwrap();
        } else {
            assert!(result.is_err());
        }
    });
    let socket = TcpStream::connect(addr).await.unwrap();
    let name = ServerName::try_from(host.to_owned()).unwrap();
    let result = TlsConnector::from(Arc::new(client))
        .connect(name, socket)
        .await;
    if let Some(group) = expected {
        let mut stream = result.unwrap();
        assert_eq!(
            stream.get_ref().1.protocol_version(),
            Some(ProtocolVersion::TLSv1_3)
        );
        assert_eq!(
            stream
                .get_ref()
                .1
                .negotiated_key_exchange_group()
                .unwrap()
                .name(),
            group
        );
        stream.write_all(b"ping").await.unwrap();
        let mut response = [0; 4];
        stream.read_exact(&mut response).await.unwrap();
        assert_eq!(&response, b"pong");
    } else {
        assert!(result.is_err());
    }
    server.await.unwrap();
}

#[tokio::test]
async fn pure_tls_requires_the_configured_group_and_authenticates_the_peer() {
    let certs = certificates();
    let mut roots = RootCertStore::empty();
    roots.add(certs.authority.clone()).unwrap();
    let strict = || client_config(TlsKeyExchange::default(), roots.clone()).unwrap();
    let pure = || {
        peer(
            &certs,
            aws_lc_rs::kx_group::MLKEM768,
            &rustls::version::TLS13,
        )
    };
    round_trip(strict(), pure(), "fixture.test", Some(NamedGroup::MLKEM768)).await;
    round_trip(strict(), pure(), "another.test", None).await;
    round_trip(
        client_config(TlsKeyExchange::default(), RootCertStore::empty()).unwrap(),
        pure(),
        "fixture.test",
        None,
    )
    .await;
    for (group, version) in [
        (aws_lc_rs::kx_group::X25519MLKEM768, &rustls::version::TLS13),
        (aws_lc_rs::kx_group::X25519, &rustls::version::TLS13),
        (aws_lc_rs::kx_group::X25519, &rustls::version::TLS12),
        (aws_lc_rs::kx_group::MLKEM1024, &rustls::version::TLS13),
    ] {
        round_trip(strict(), peer(&certs, group, version), "fixture.test", None).await;
    }
    round_trip(
        client_config(TlsKeyExchange::PureMlKem1024, roots.clone()).unwrap(),
        peer(
            &certs,
            aws_lc_rs::kx_group::MLKEM1024,
            &rustls::version::TLS13,
        ),
        "fixture.test",
        Some(NamedGroup::MLKEM1024),
    )
    .await;

    let pem = tempfile::tempdir().unwrap();
    let certificate = pem.path().join("chain.pem");
    let key = pem.path().join("key.pem");
    std::fs::write(&certificate, certs.server_cert_pem).unwrap();
    std::fs::write(&key, certs.server_key_pem).unwrap();
    let server = rf_tls::server_config(TlsKeyExchange::default(), &certificate, &key).unwrap();
    assert_eq!(server.send_tls13_tickets, 0);
    assert!(!server.ticketer.enabled());
    assert!(!server.session_storage.can_cache());
    round_trip(strict(), server, "fixture.test", Some(NamedGroup::MLKEM768)).await;
}

// Third-party callers can still use rustls' process-provider constructor.
#[allow(deprecated)]
#[tokio::test]
async fn process_provider_keeps_default_rustls_consumers_on_pure_tls() {
    rf_tls::install_default_provider().unwrap();
    rf_tls::install_default_provider().unwrap();
    let provider = rustls::crypto::CryptoProvider::get_default().unwrap();
    assert_eq!(provider.kx_groups.len(), 1);
    assert_eq!(provider.kx_groups[0].name(), NamedGroup::MLKEM768);
    assert!(provider
        .cipher_suites
        .iter()
        .all(|suite| suite.version() == &rustls::version::TLS13));

    let certs = certificates();
    let mut roots = RootCertStore::empty();
    roots.add(certs.authority.clone()).unwrap();
    let client = || {
        rustls::ClientConfig::builder()
            .with_root_certificates(roots.clone())
            .with_no_client_auth()
    };
    round_trip(
        client(),
        peer(
            &certs,
            aws_lc_rs::kx_group::MLKEM768,
            &rustls::version::TLS13,
        ),
        "fixture.test",
        Some(NamedGroup::MLKEM768),
    )
    .await;
    round_trip(
        client(),
        peer(&certs, aws_lc_rs::kx_group::X25519, &rustls::version::TLS12),
        "fixture.test",
        None,
    )
    .await;
}

#[test]
fn fips203_encapsulation_round_trip_for_each_parameter_set() {
    for (policy, public_len, ciphertext_len) in [
        (TlsKeyExchange::PureMlKem768, 1184, 1088),
        (TlsKeyExchange::PureMlKem1024, 1568, 1568),
    ] {
        let key = rf_tls::DecapsulationKey::generate(policy).unwrap();
        let public = key.public_key().unwrap();
        assert_eq!(public.len(), public_len);
        let exchange = rf_tls::encapsulate(policy, &public).unwrap();
        assert_eq!(exchange.ciphertext.len(), ciphertext_len);
        let recovered = rf_tls::decapsulate(&key, &exchange.ciphertext).unwrap();
        assert_eq!(exchange.secret.as_ref(), recovered.as_ref());
        assert_eq!(recovered.as_ref().len(), 32);
        assert!(rf_tls::encapsulate(policy, &public[..public_len - 1]).is_err());
        assert!(rf_tls::decapsulate(&key, &exchange.ciphertext[..ciphertext_len - 1]).is_err());
    }
    assert_eq!(
        pure_crypto_provider(TlsKeyExchange::default()).kx_groups[0].name(),
        NamedGroup::MLKEM768
    );
}
