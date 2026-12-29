//! An AWS Smithy HTTP client with an explicit TLS 1.3 ML-KEM-only configuration.

use crate::{client_config, webpki_roots, Error, TlsKeyExchange};
use aws_smithy_runtime_api::{
    client::{
        http::{
            http_client_fn, HttpConnector, HttpConnectorFuture, SharedHttpClient,
            SharedHttpConnector,
        },
        result::ConnectorError,
    },
    http::{Request as HttpRequest, Response as HttpResponse},
};
use aws_smithy_types::body::SdkBody;
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_timeout::TimeoutConnector;
use hyper_util::{
    client::legacy::{connect::HttpConnector as TcpConnector, Client},
    rt::{TokioExecutor, TokioTimer},
};
use rustls::RootCertStore;
use std::{collections::HashMap, error::Error as _, net::SocketAddr, sync::Mutex, time::Duration};

type Transport = Client<TimeoutConnector<HttpsConnector<TcpConnector>>, SdkBody>;

#[derive(Clone)]
struct Connector {
    client: Transport,
    read_timeout: Option<Duration>,
    plaintext: PlainHttp,
}

#[derive(Clone, Copy)]
enum PlainHttp {
    Denied,
    Configured(SocketAddr),
    ExplicitLoopback,
}

impl PlainHttp {
    fn permits(self, uri: &http::Uri) -> bool {
        if uri.scheme_str() != Some("http") {
            return false;
        }
        let Some(address) = loopback_address(uri) else {
            return false;
        };
        match self {
            Self::Denied => false,
            Self::Configured(endpoint) => endpoint == address,
            Self::ExplicitLoopback => true,
        }
    }
}

impl std::fmt::Debug for Connector {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt.write_str("PureMlKemAwsConnector")
    }
}

/// Make a standard AWS HTTP client with verified TLS. Plain HTTP is disabled.
pub fn http_client() -> Result<SharedHttpClient, Error> {
    http_client_with_roots(webpki_roots(), false)
}

/// Configure an explicit service endpoint. AWS credentials and API calls share
/// the same strict connector. An HTTP emulator authorizes only its literal loopback socket.
pub fn http_client_for_endpoint(
    endpoint: Option<&str>,
    roots: RootCertStore,
) -> Result<SharedHttpClient, Error> {
    let plaintext = if let Some(endpoint) = endpoint {
        let endpoint = endpoint
            .parse::<http::Uri>()
            .map_err(|_| Error::InvalidEndpoint)?;
        if endpoint
            .authority()
            .is_some_and(|authority| authority.as_str().contains('@'))
        {
            return Err(Error::InvalidEndpoint);
        }
        match endpoint.scheme_str() {
            Some("https") if endpoint.host().is_some() => PlainHttp::Denied,
            Some("http") => {
                PlainHttp::Configured(loopback_address(&endpoint).ok_or(Error::InvalidEndpoint)?)
            }
            _ => return Err(Error::InvalidEndpoint),
        }
    } else {
        PlainHttp::Denied
    };
    connect_with_policy(roots, plaintext)
}

fn loopback_address(uri: &http::Uri) -> Option<SocketAddr> {
    let authority = uri.authority()?;
    if authority.as_str().contains('@') {
        return None;
    }
    let ip = authority
        .host()
        .trim_matches(['[', ']'])
        .parse::<std::net::IpAddr>()
        .ok()?;
    let port = match authority.port_u16() {
        Some(port) => port,
        None if authority.as_str() == authority.host() => 80,
        None => return None,
    };
    let ip = ip.to_canonical();
    ip.is_loopback().then(|| SocketAddr::new(ip, port))
}

/// Use supplied trust roots. Explicit loopback HTTP is available for a local
/// emulator. This exception requires a literal loopback IP address.
pub fn http_client_with_roots(
    roots: RootCertStore,
    allow_loopback_http: bool,
) -> Result<SharedHttpClient, Error> {
    connect_with_policy(
        roots,
        if allow_loopback_http {
            PlainHttp::ExplicitLoopback
        } else {
            PlainHttp::Denied
        },
    )
}

fn connect_with_policy(
    roots: RootCertStore,
    plaintext: PlainHttp,
) -> Result<SharedHttpClient, Error> {
    let config = client_config(TlsKeyExchange::default(), roots)?;
    let tls = HttpsConnectorBuilder::new()
        .with_tls_config(config)
        .https_or_http()
        .enable_http1()
        .enable_http2()
        .build();
    let pools = Mutex::new(HashMap::new());
    Ok(http_client_fn(move |settings, _| {
        let key = (settings.connect_timeout(), settings.read_timeout());
        let mut pools = pools.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(connector) = pools.get(&key) {
            return SharedHttpConnector::clone(connector);
        }
        let connector =
            SharedHttpConnector::new(connection_pool(tls.clone(), key.0, key.1, plaintext));
        if pools.len() >= 16 {
            pools.clear();
        }
        pools.insert(key, connector.clone());
        connector
    }))
}

fn connection_pool(
    tls: HttpsConnector<TcpConnector>,
    connect_timeout: Option<Duration>,
    read_timeout: Option<Duration>,
    plaintext: PlainHttp,
) -> Connector {
    let mut transport = TimeoutConnector::new(tls);
    transport.set_connect_timeout(connect_timeout);
    let client = Client::builder(TokioExecutor::new())
        .pool_timer(TokioTimer::new())
        .retry_canceled_requests(false)
        .build(transport);
    Connector {
        client,
        read_timeout,
        plaintext,
    }
}

impl HttpConnector for Connector {
    fn call(&self, request: HttpRequest) -> HttpConnectorFuture {
        let client = self.client.clone();
        let deadline = self.read_timeout;
        let plaintext = self.plaintext;
        HttpConnectorFuture::new(async move {
            let request = request
                .try_into_http1x()
                .map_err(|error| ConnectorError::user(error.into()))?;
            let uri = request.uri();
            if !(uri.scheme_str() == Some("https") || plaintext.permits(uri)) {
                return Err(ConnectorError::user(
                    "AWS transport requires pure ML-KEM TLS".into(),
                ));
            }
            let response = client.request(request);
            let response = match deadline {
                Some(limit) => tokio::time::timeout(limit, response)
                    .await
                    .map_err(|error| ConnectorError::timeout(error.into()))?,
                None => response.await,
            }
            .map_err(|error| {
                if error
                    .source()
                    .and_then(|source| source.downcast_ref::<std::io::Error>())
                    .is_some_and(|source| source.kind() == std::io::ErrorKind::TimedOut)
                {
                    ConnectorError::timeout(error.into())
                } else {
                    ConnectorError::io(error.into())
                }
            })?;
            HttpResponse::try_from(response.map(SdkBody::from_body_1_x))
                .map_err(|error| ConnectorError::other(error.into(), None))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::{
        crypto::{aws_lc_rs, SupportedKxGroup},
        pki_types::PrivatePkcs8KeyDer,
        NamedGroup, ServerConfig,
    };
    use std::sync::Arc;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };
    use tokio_rustls::TlsAcceptor;

    async fn fixture(
        group: &'static dyn SupportedKxGroup,
    ) -> (
        Connector,
        std::net::SocketAddr,
        tokio::task::JoinHandle<Option<NamedGroup>>,
    ) {
        let certificate = rcgen::generate_simple_self_signed(vec!["127.0.0.1".into()]).unwrap();
        let der = certificate.cert.der().clone();
        let server_key = PrivatePkcs8KeyDer::from(certificate.signing_key.serialize_der()).into();
        let mut provider = aws_lc_rs::default_provider();
        provider.kx_groups = vec![group];
        let config = ServerConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![der.clone()], server_key)
            .unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(der).unwrap();
        let tls = HttpsConnectorBuilder::new()
            .with_tls_config(client_config(TlsKeyExchange::default(), roots).unwrap())
            .https_or_http()
            .enable_http1()
            .enable_http2()
            .build();
        let client = connection_pool(
            tls,
            Some(Duration::from_secs(3)),
            Some(Duration::from_secs(3)),
            PlainHttp::Denied,
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = TlsAcceptor::from(Arc::new(config))
                .accept(socket)
                .await
                .ok()?;
            let negotiated = socket.get_ref().1.negotiated_key_exchange_group()?.name();
            let mut bytes = Vec::new();
            let mut buffer = [0; 1024];
            while !bytes.ends_with(b"fixture-upload") {
                let count = socket.read(&mut buffer).await.unwrap();
                assert!(count > 0);
                bytes.extend_from_slice(&buffer[..count]);
            }
            assert!(bytes.starts_with(b"PUT /test-bucket/a/../%2F HTTP/1.1\r\n"));
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await
                .unwrap();
            socket.shutdown().await.unwrap();
            Some(negotiated)
        });
        (client, address, server)
    }

    #[test]
    fn configured_plaintext_fixture_is_limited_to_its_exact_loopback_socket() {
        let endpoint = "http://127.0.0.1:3080/fixture".parse().unwrap();
        let policy = PlainHttp::Configured(loopback_address(&endpoint).unwrap());
        assert!(policy.permits(&"http://127.0.0.1:3080/bucket/object".parse().unwrap()));
        for forbidden in [
            "http://127.0.0.1:3081/bucket",
            "http://127.0.0.2:3080/bucket",
            "http://localhost:3080/bucket",
            "http://127.0.0.1:3080@127.0.0.1:3080/bucket",
        ] {
            assert!(
                !forbidden.parse().is_ok_and(|uri| policy.permits(&uri)),
                "{forbidden}"
            );
        }
    }

    #[tokio::test]
    async fn smithy_connector_only_completes_pure_ml_kem() {
        for (group, expected) in [
            (aws_lc_rs::kx_group::MLKEM768, Some(NamedGroup::MLKEM768)),
            (aws_lc_rs::kx_group::X25519, None),
            (aws_lc_rs::kx_group::X25519MLKEM768, None),
        ] {
            let (client, address, server) = fixture(group).await;
            let request = http::Request::put(format!("https://{address}/test-bucket/a/../%2F"))
                .header("content-length", "14")
                .body(SdkBody::from("fixture-upload"))
                .unwrap();
            let result = client.call(HttpRequest::try_from(request).unwrap()).await;
            if expected.is_some() {
                assert_eq!(result.unwrap().status().as_u16(), 200);
            } else {
                assert!(result.is_err());
            }
            assert_eq!(server.await.unwrap(), expected);
        }
    }
}
