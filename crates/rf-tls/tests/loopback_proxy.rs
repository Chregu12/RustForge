//! Disposable TLS bridge used by local AWS/Redis/WebSocket protocol tests.

use rf_tls::rustls::{crypto::aws_lc_rs, pki_types::PrivatePkcs8KeyDer, ServerConfig};
use std::{net::SocketAddr, path::PathBuf, sync::Arc};
use tokio::{
    io::copy_bidirectional,
    net::{TcpListener, TcpStream},
};
use tokio_rustls::TlsAcceptor;

fn loopback(variable: &str) -> SocketAddr {
    let address: SocketAddr = std::env::var(variable).unwrap().parse().unwrap();
    assert!(
        address.ip().is_loopback(),
        "fixture accepts only loopback endpoints"
    );
    address
}

#[tokio::test]
#[ignore = "run as a disposable test subprocess with explicit loopback fixture addresses"]
async fn run_loopback_proxy() {
    let listen = loopback("RF_TLS_FIXTURE_LISTEN");
    let target = loopback("RF_TLS_FIXTURE_TARGET");
    let ca = PathBuf::from(std::env::var_os("RF_TLS_FIXTURE_CA").unwrap());
    let mode = std::env::var("RF_TLS_FIXTURE_GROUP").unwrap_or_else(|_| "MLKEM768".into());
    let group = match mode.as_str() {
        "MLKEM768" => aws_lc_rs::kx_group::MLKEM768,
        "X25519" => aws_lc_rs::kx_group::X25519,
        "X25519MLKEM768" => aws_lc_rs::kx_group::X25519MLKEM768,
        _ => panic!("unknown fixture group"),
    };
    let mut provider = aws_lc_rs::default_provider();
    provider.kx_groups = vec![group];
    let certificate =
        rcgen::generate_simple_self_signed(vec!["localhost".into(), listen.ip().to_string()])
            .unwrap();
    let config = ServerConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rf_tls::rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![certificate.cert.der().clone()],
            PrivatePkcs8KeyDer::from(certificate.signing_key.serialize_der()).into(),
        )
        .unwrap();
    let listener = TcpListener::bind(listen).await.unwrap();
    if let Some(path) = std::env::var_os("RF_TLS_FIXTURE_BOUND_ADDR") {
        std::fs::write(path, listener.local_addr().unwrap().to_string()).unwrap();
    }
    std::fs::write(ca, certificate.cert.pem()).unwrap();
    let front = TlsAcceptor::from(Arc::new(config));
    loop {
        let (socket, peer) = listener.accept().await.unwrap();
        assert!(peer.ip().is_loopback());
        let front = front.clone();
        tokio::spawn(async move {
            let Ok(mut incoming) = front.accept(socket).await else {
                return;
            };
            let negotiated = incoming
                .get_ref()
                .1
                .negotiated_key_exchange_group()
                .unwrap();
            assert_eq!(negotiated.name(), group.name());
            println!("Negotiated {:?}", negotiated.name());
            let Ok(mut outgoing) = TcpStream::connect(target).await else {
                return;
            };
            let _ = copy_bidirectional(&mut incoming, &mut outgoing).await;
        });
    }
}
