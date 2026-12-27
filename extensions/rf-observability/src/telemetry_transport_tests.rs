use super::*;
use opentelemetry_proto::tonic::collector::trace::v1::{
    trace_service_client::TraceServiceClient,
    trace_service_server::{TraceService, TraceServiceServer},
    ExportTraceServiceRequest, ExportTraceServiceResponse,
};
use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair};
use rf_tls::rustls::{
    crypto::{aws_lc_rs, SupportedKxGroup},
    pki_types::PrivatePkcs8KeyDer,
    version, NamedGroup, ProtocolVersion, ServerConfig,
};
use tokio::{net::TcpListener, sync::mpsc, time::timeout};
use tokio_rustls::TlsAcceptor;
use tonic::{transport::Server, Request, Response, Status};

struct Collector(mpsc::UnboundedSender<()>);

#[tonic::async_trait]
impl TraceService for Collector {
    async fn export(
        &self,
        _: Request<ExportTraceServiceRequest>,
    ) -> Result<Response<ExportTraceServiceResponse>, Status> {
        self.0.send(()).map_err(|_| Status::unavailable("closed"))?;
        Ok(Response::new(ExportTraceServiceResponse::default()))
    }
}

async fn fixture(
    group: &'static dyn SupportedKxGroup,
    with_h2: bool,
    correct_identity: bool,
    trust_ca: bool,
) {
    let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = CertifiedIssuer::self_signed(ca, KeyPair::generate().unwrap()).unwrap();
    let key = KeyPair::generate().unwrap();
    let name = if correct_identity {
        "127.0.0.1"
    } else {
        "wrong.invalid"
    };
    let cert = CertificateParams::new(vec![name.into()])
        .unwrap()
        .signed_by(&key, &ca)
        .unwrap();
    let mut provider = aws_lc_rs::default_provider();
    provider.kx_groups = vec![group];
    let mut config = ServerConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
        )
        .unwrap();
    if with_h2 {
        config.alpn_protocols.push(b"h2".to_vec());
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("https://{}", listener.local_addr().unwrap());
    let (mut proxy, io) = tokio::io::duplex(65536);
    let peer = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        if let Ok(mut wire) = TlsAcceptor::from(Arc::new(config)).accept(tcp).await {
            assert_eq!(
                wire.get_ref().1.protocol_version(),
                Some(ProtocolVersion::TLSv1_3)
            );
            assert_eq!(
                wire.get_ref()
                    .1
                    .negotiated_key_exchange_group()
                    .unwrap()
                    .name(),
                group.name()
            );
            let _ = tokio::io::copy_bidirectional(&mut wire, &mut proxy).await;
        }
    });
    let (exports, mut delivered) = mpsc::unbounded_channel();
    let collector = tokio::spawn(
        Server::builder()
            .add_service(TraceServiceServer::new(Collector(exports)))
            .serve_with_incoming(tokio_stream::iter([Ok::<_, std::io::Error>(io)])),
    );
    let config = OtelConfig {
        endpoint,
        timeout_seconds: 2,
        use_tls: true,
        ..Default::default()
    };
    let roots = if trust_ca {
        rf_tls::roots_from_pem(ca.pem().as_bytes()).unwrap()
    } else {
        rf_tls::webpki_roots()
    };
    let channel = collector_channel(&config, roots).unwrap();
    let result = timeout(
        Duration::from_secs(4),
        TraceServiceClient::new(channel).export(ExportTraceServiceRequest::default()),
    )
    .await
    .unwrap();
    if group.name() == NamedGroup::MLKEM768 && with_h2 && correct_identity && trust_ca {
        result.unwrap();
        delivered.try_recv().unwrap();
    } else {
        assert!(result.is_err());
        assert!(delivered.try_recv().is_err());
    }
    peer.abort();
    collector.abort();
}

#[tokio::test]
async fn real_otlp_grpc_checks_the_named_group_peer_identity_and_http2() {
    use aws_lc_rs::kx_group::{MLKEM768, X25519, X25519MLKEM768};
    fixture(MLKEM768, true, true, true).await;
    fixture(MLKEM768, true, true, false).await;
    fixture(MLKEM768, true, false, true).await;
    fixture(MLKEM768, false, true, true).await;
    fixture(X25519, true, true, true).await;
    fixture(X25519MLKEM768, true, true, true).await;
}

#[tokio::test]
async fn clear_otlp_is_local_only() {
    let mut config = OtelConfig {
        use_tls: false,
        ..Default::default()
    };
    for endpoint in [
        "http://192.0.2.1:4317",
        "http://localhost@192.0.2.1:4317",
        "http://collector.invalid:4317",
    ] {
        config.endpoint = endpoint.into();
        assert!(collector_channel(&config, rf_tls::webpki_roots()).is_err());
    }
    config.endpoint = "http://localhost:4317".into();
    assert!(collector_channel(&config, rf_tls::webpki_roots()).is_ok());
}
