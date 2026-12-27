//! Verify HTTPS through the public facade and the persistent worker transport.
use axum::{extract::ConnectInfo, routing::get, Router};
use rf::{tls, Application};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tls::rustls::{
    crypto::aws_lc_rs, pki_types::ServerName, ClientConfig, NamedGroup, ProtocolVersion,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tokio_rustls::TlsConnector;

struct Credentials {
    tls: tls::Https,
    pem: String,
}

fn credentials() -> Credentials {
    let identity = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cert = dir.path().join("server cert.pem");
    let key = dir.path().join("server key.pem");
    let pem = identity.cert.pem();
    std::fs::write(&cert, &pem).unwrap();
    std::fs::write(&key, identity.signing_key.serialize_pem()).unwrap();
    Credentials {
        tls: tls::Https::new(cert, key).unwrap(),
        pem,
    }
}

fn routes() -> Router {
    Router::new().route(
        "/peer",
        get(|ConnectInfo(peer): ConnectInfo<SocketAddr>| async move {
            ([("x-connected-peer", peer.to_string())], peer.to_string())
        }),
    )
}

async fn exercise(address: SocketAddr, pem: &str) {
    let roots = tls::roots_from_pem(pem.as_bytes()).unwrap();
    let host = ServerName::from(address.ip());
    // One silent client must not block the next handshake or shutdown.
    let _silent = TcpStream::connect(address).await.unwrap();
    for group in [
        aws_lc_rs::kx_group::X25519,
        aws_lc_rs::kx_group::X25519MLKEM768,
    ] {
        let mut provider = aws_lc_rs::default_provider();
        provider.kx_groups = vec![group];
        let config = ClientConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[&tls::rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots.clone())
            .with_no_client_auth();
        let socket = TcpStream::connect(address).await.unwrap();
        assert!(TlsConnector::from(Arc::new(config))
            .connect(host.clone(), socket)
            .await
            .is_err());
    }
    let mut config = tls::client_config(Default::default(), roots.clone()).unwrap();
    config.alpn_protocols.push(b"http/1.1".to_vec());
    let client = TlsConnector::from(Arc::new(config));
    let socket = TcpStream::connect(address).await.unwrap();
    let local = socket.local_addr().unwrap();
    let mut stream = client.connect(host, socket).await.unwrap();
    let negotiated = stream.get_ref().1;
    assert_eq!(
        negotiated.protocol_version(),
        Some(ProtocolVersion::TLSv1_3)
    );
    assert_eq!(
        negotiated.negotiated_key_exchange_group().unwrap().name(),
        NamedGroup::MLKEM768
    );
    assert_eq!(negotiated.alpn_protocol(), Some(b"http/1.1".as_slice()));
    stream
        .write_all(b"GET /peer HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    let (headers, _) = response.split_once("\r\n\r\n").unwrap();
    assert!(headers
        .lines()
        .any(|line| line.eq_ignore_ascii_case(&format!("x-connected-peer: {local}"))));

    let mut h2 = tls::client_config(Default::default(), roots).unwrap();
    h2.alpn_protocols = vec![b"h2".to_vec()];
    let reply = reqwest::Client::builder()
        .use_preconfigured_tls(h2)
        .https_only(true)
        .no_proxy()
        .build()
        .unwrap()
        .get(format!("https://{address}/peer"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(reply.version(), reqwest::Version::HTTP_2);
    let peer = reply.headers()["x-connected-peer"]
        .to_str()
        .unwrap()
        .parse::<SocketAddr>()
        .unwrap();
    assert!(peer.ip().is_loopback());
    assert_eq!(reply.text().await.unwrap(), peer.to_string());
}

#[tokio::test]
async fn application_accepts_pure_tls_and_preserves_connect_info() {
    let keys = credentials();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (done, signal) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(Application::from_router(routes()).serve_until(
        listener,
        Some(keys.tls),
        async {
            let _ = signal.await;
        },
    ));
    timeout(Duration::from_secs(5), exercise(address, &keys.pem))
        .await
        .unwrap();
    let _idle = TcpStream::connect(address).await.unwrap();
    done.send(()).unwrap();
    timeout(Duration::from_secs(3), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[cfg(feature = "octane")]
#[tokio::test]
async fn octane_tls_survives_worker_reload_and_stops_during_handshake() {
    let keys = credentials();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let pool = rf::Octane::boot(
        rf::octane::Options {
            workers: 2,
            ..Default::default()
        },
        |_| async { Ok(routes()) },
    )
    .await
    .unwrap();
    let server = pool.clone();
    let task = tokio::spawn(async move { server.serve_tls(listener, keys.tls).await });
    timeout(Duration::from_secs(5), exercise(address, &keys.pem))
        .await
        .unwrap();
    assert!(pool.status(address).https);
    pool.reload().await.unwrap();
    assert!(pool.status(address).https);
    timeout(Duration::from_secs(5), exercise(address, &keys.pem))
        .await
        .unwrap();
    let _idle = TcpStream::connect(address).await.unwrap();
    pool.stop();
    timeout(Duration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(!pool.status(address).https);
}
