//! Streaming HTTP and WebSocket routing for project-specific loopback domains.

use crate::{SailError, SailResult};
use axum::{
    body::Body,
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, Version},
    response::{IntoResponse, Response},
    Router,
};
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    future::{pending, Future},
    io::Write,
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

#[path = "route_daemon.rs"]
mod daemon;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Config {
    port: u16,
    #[serde(default)]
    routes: BTreeMap<String, u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tls: Option<TlsFiles>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TlsFiles {
    cert: PathBuf,
    key: PathBuf,
}

#[derive(clap::Subcommand)]
pub enum Action {
    Serve,
    /// Start the project proxy in the background.
    Start,
    /// Stop the running project proxy.
    Stop,
    /// Show the project proxy's lifecycle status.
    Status,
    #[command(hide = true, name = "__serve-daemon")]
    Daemon,
    Link {
        domain: String,
        upstream: u16,
    },
    /// Link a local service by its HTTP URL.
    Proxy {
        domain: String,
        upstream: String,
    },
    #[command(alias = "unproxy")]
    Unlink {
        domain: String,
    },
    #[command(alias = "proxies")]
    Links,
    Secure {
        cert: PathBuf,
        key: PathBuf,
    },
    Unsecure,
    Doctor,
}

pub async fn execute(file: &Path, action: Action) -> SailResult<()> {
    match action {
        Action::Serve => return serve(file).await,
        Action::Start => return daemon::start(file).await,
        Action::Stop => return daemon::stop(file).await,
        Action::Status => return daemon::status(file).await,
        Action::Daemon => return daemon::run(file).await,
        _ => {}
    }
    let mut config = read_config(
        file,
        matches!(action, Action::Link { .. } | Action::Proxy { .. }),
    )?;
    match action {
        Action::Serve | Action::Start | Action::Stop | Action::Status | Action::Daemon => {
            unreachable!()
        }
        Action::Link { domain, upstream } => link(&mut config, &domain, upstream)?,
        Action::Proxy { domain, upstream } => {
            link(&mut config, &domain, upstream_port(&upstream)?)?
        }
        Action::Unlink { domain } => {
            if config.routes.remove(&domain_name(&domain)?).is_none() {
                return Err(SailError::ConfigError("domain is not linked".into()));
            }
        }
        Action::Secure { cert, key } => {
            config.tls = Some(TlsFiles {
                cert: cert.canonicalize()?,
                key: key.canonicalize()?,
            });
            load_tls(file, &config)?;
        }
        Action::Unsecure => config.tls = None,
        Action::Links | Action::Doctor => {
            validate_routes(config.port, config.routes.iter())?;
            let diagnose = matches!(action, Action::Doctor);
            if diagnose {
                load_tls(file, &config)?;
            }
            let scheme = if config.tls.is_some() {
                "https"
            } else {
                "http"
            };
            let mut unavailable = false;
            for (name, port) in &config.routes {
                println!("{scheme}://{name}:{} -> 127.0.0.1:{port}", config.port);
                if diagnose {
                    let reachable = tokio::time::timeout(
                        Duration::from_secs(1),
                        tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, *port)),
                    )
                    .await
                    .is_ok_and(|result| result.is_ok());
                    println!(
                        "  upstream TCP {}",
                        if reachable { "ready" } else { "unreachable" }
                    );
                    unavailable |= !reachable;
                }
            }
            return if unavailable {
                Err(SailError::CommandError(
                    "one or more linked applications are unreachable".into(),
                ))
            } else {
                Ok(())
            };
        }
    }
    validate_routes(config.port, config.routes.iter())?;
    write_config(file, &config)
}

fn link(config: &mut Config, domain: &str, upstream: u16) -> SailResult<()> {
    let name = domain_name(domain)?;
    if config.routes.contains_key(&name) {
        return Err(SailError::ConfigError(
            "domain already linked; unlink it first".into(),
        ));
    }
    config.routes.insert(name, upstream);
    Ok(())
}

fn upstream_port(url: &str) -> SailResult<u16> {
    let error =
        || SailError::ConfigError("expected http://127.0.0.1:PORT or http://localhost:PORT".into());
    let uri = url.parse::<Uri>().map_err(|_| error())?;
    if uri.scheme_str() != Some("http")
        || !matches!(uri.host(), Some("127.0.0.1" | "localhost"))
        || uri
            .authority()
            .is_some_and(|authority| authority.as_str().contains('@'))
        || uri
            .path_and_query()
            .is_some_and(|path| path.as_str() != "/")
    {
        return Err(error());
    }
    uri.port_u16().filter(|port| *port > 0).ok_or_else(error)
}

fn parent_path(file: &Path) -> &Path {
    file.parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn read_config(file: &Path, create: bool) -> SailResult<Config> {
    match std::fs::read_to_string(file) {
        Ok(content) => {
            toml::from_str(&content).map_err(|error| SailError::ConfigError(error.to_string()))
        }
        Err(error) if create && error.kind() == std::io::ErrorKind::NotFound => Ok(Config {
            port: 8787,
            routes: BTreeMap::new(),
            tls: None,
        }),
        Err(error) => Err(error.into()),
    }
}

fn write_config(file: &Path, config: &Config) -> SailResult<()> {
    let content = toml::to_string_pretty(config)
        .map_err(|error| SailError::ConfigError(error.to_string()))?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent_path(file))?;
    temporary.write_all(content.as_bytes())?;
    temporary.persist(file).map_err(|error| error.error)?;
    Ok(())
}

fn domain_name(value: &str) -> SailResult<String> {
    let mut name = value.to_ascii_lowercase();
    if !name.contains('.') {
        name.push_str(".localhost");
    }
    if valid_domain(&name) {
        Ok(name)
    } else {
        Err(SailError::ConfigError(
            "expected a name under .localhost or .test".into(),
        ))
    }
}

fn valid_domain(name: &str) -> bool {
    name.len() <= 253
        && (name.ends_with(".localhost") || name.ends_with(".test"))
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        })
}

fn validate_routes<'a>(
    proxy: u16,
    routes: impl IntoIterator<Item = (&'a String, &'a u16)>,
) -> SailResult<()> {
    if routes
        .into_iter()
        .any(|(name, port)| *port == 0 || *port == proxy || !valid_domain(name))
    {
        return Err(SailError::ConfigError(
            "configure .localhost or .test domains with loopback upstream ports different from the proxy"
                .into(),
        ));
    }
    Ok(())
}

fn load_tls(file: &Path, config: &Config) -> SailResult<Option<rf_tls::Https>> {
    config
        .tls
        .as_ref()
        .map(|tls| {
            let directory = parent_path(file);
            rf_tls::Https::with_group(
                directory.join(&tls.cert),
                directory.join(&tls.key),
                rf_tls::TlsKeyExchange::PureMlKem768,
            )
            .map_err(Into::into)
        })
        .transpose()
}

async fn prepare(
    file: &Path,
) -> SailResult<(
    tokio::net::TcpListener,
    HashMap<String, u16>,
    Option<rf_tls::Https>,
)> {
    let config = read_config(file, false)?;
    let tls = load_tls(file, &config)?;
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, config.port)).await?;
    let routes = config.routes.into_iter().collect();
    validate_listener(&listener, &routes)?;
    Ok((listener, routes, tls))
}

pub async fn serve(file: &Path) -> SailResult<()> {
    let (listener, routes, tls) = prepare(file).await?;
    println!(
        "{}://localhost:{}",
        if tls.is_some() { "https" } else { "http" },
        listener.local_addr()?.port()
    );
    serve_with_transport(listener, routes, tls, pending()).await
}

pub async fn serve_listener(
    listener: tokio::net::TcpListener,
    routes: HashMap<String, u16>,
) -> SailResult<()> {
    serve_with_transport(listener, routes, None, pending()).await
}

pub async fn serve_https_listener(
    listener: tokio::net::TcpListener,
    routes: HashMap<String, u16>,
    cert: &Path,
    key: &Path,
) -> SailResult<()> {
    let https = rf_tls::Https::with_group(cert, key, rf_tls::TlsKeyExchange::PureMlKem768)?;
    serve_with_transport(listener, routes, Some(https), pending()).await
}

fn validate_listener(
    listener: &tokio::net::TcpListener,
    routes: &HashMap<String, u16>,
) -> SailResult<()> {
    let address = listener.local_addr()?;
    validate_routes(address.port(), routes)?;
    if !address.ip().is_loopback() || routes.is_empty() {
        return Err(SailError::ConfigError(
            "routing requires a loopback listener and at least one route".into(),
        ));
    }
    Ok(())
}

async fn serve_with_transport(
    listener: tokio::net::TcpListener,
    routes: HashMap<String, u16>,
    tls: Option<rf_tls::Https>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> SailResult<()> {
    validate_listener(&listener, &routes)?;
    let scheme = if tls.is_some() { "https" } else { "http" };
    let router = Router::new()
        .fallback(forward)
        .with_state(Arc::new(Routes { routes, scheme }));
    if let Some(https) = tls {
        axum::serve(
            TlsListener {
                listener,
                https,
                handshakes: tokio::task::JoinSet::new(),
            },
            router,
        )
        .with_graceful_shutdown(shutdown)
        .await?;
    } else {
        axum::serve(listener, router)
            .with_graceful_shutdown(shutdown)
            .await?;
    }
    Ok(())
}

type TlsConnection = (
    tokio_rustls::server::TlsStream<tokio::net::TcpStream>,
    SocketAddr,
);

struct TlsListener {
    listener: tokio::net::TcpListener,
    https: rf_tls::Https,
    handshakes: tokio::task::JoinSet<std::io::Result<TlsConnection>>,
}

impl axum::serve::Listener for TlsListener {
    type Io = tokio_rustls::server::TlsStream<tokio::net::TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> TlsConnection {
        loop {
            tokio::select! {
                (stream, address) = axum::serve::Listener::accept(&mut self.listener), if self.handshakes.len() < 16 => {
                    let https = self.https.clone();
                    self.handshakes.spawn(async move {
                        https.accept(stream, Duration::from_secs(5)).await.map(|stream| (stream, address))
                    });
                }
                result = self.handshakes.join_next(), if !self.handshakes.is_empty() => {
                    if let Some(Ok(Ok(connection))) = result {
                        return connection;
                    }
                }
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.listener.local_addr()
    }
}

struct Routes {
    routes: HashMap<String, u16>,
    scheme: &'static str,
}

fn websocket(headers: &HeaderMap) -> bool {
    let mut protocols = headers.get_all("upgrade").iter();
    let websocket = protocols
        .next()
        .and_then(|value| value.to_str().ok())
        .is_some_and(|protocol| protocol.eq_ignore_ascii_case("websocket"));
    websocket
        && protocols.next().is_none()
        && connection_fields(headers).any(|field| field.eq_ignore_ascii_case("upgrade"))
}

fn connection_fields(headers: &HeaderMap) -> impl Iterator<Item = &str> {
    headers
        .get_all("connection")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
}

fn mark_websocket(headers: &mut HeaderMap) {
    headers.insert("connection", HeaderValue::from_static("upgrade"));
    headers.insert("upgrade", HeaderValue::from_static("websocket"));
}

async fn forward(State(state): State<Arc<Routes>>, mut request: Request) -> Response {
    let mut hosts = request.headers().get_all("host").iter();
    let header = hosts.next();
    let host = header
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<axum::http::uri::Authority>().ok());
    let uri_host = request.uri().authority();
    if hosts.next().is_some()
        || (header.is_some() && host.is_none())
        || host
            .as_ref()
            .zip(uri_host)
            .is_some_and(|(a, b)| !a.as_str().eq_ignore_ascii_case(b.as_str()))
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Some(authority) = host
        .as_ref()
        .or(uri_host)
        .filter(|authority| !authority.as_str().contains('@'))
    else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let authority = authority.clone();
    let Some(port) = state
        .routes
        .get(&authority.host().to_ascii_lowercase())
        .copied()
    else {
        return StatusCode::NOT_FOUND.into_response();
    };

    let has_upgrade = request.headers().contains_key("upgrade");
    if request.method() == Method::CONNECT || (has_upgrade && !websocket(request.headers())) {
        return StatusCode::NOT_IMPLEMENTED.into_response();
    }
    if has_upgrade
        && (request.method() != Method::GET
            || request.version() != Version::HTTP_11
            || request
                .headers()
                .get("sec-websocket-version")
                .map(HeaderValue::as_bytes)
                != Some(b"13")
            || request
                .headers()
                .get_all("sec-websocket-key")
                .iter()
                .count()
                != 1)
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let downstream = has_upgrade.then(|| hyper::upgrade::on(&mut request));

    let (mut parts, body) = request.into_parts();
    let path = parts
        .uri
        .path_and_query()
        .cloned()
        .unwrap_or_else(|| axum::http::uri::PathAndQuery::from_static("/"));
    let Ok(uri) = Uri::builder().path_and_query(path).build() else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    parts.uri = uri;
    parts.version = Version::HTTP_11;
    sanitize(&mut parts.headers);
    if let Ok(host) = HeaderValue::from_str(authority.as_str()) {
        parts.headers.insert("host", host.clone());
        parts.headers.insert("x-forwarded-host", host);
    }
    parts
        .headers
        .insert("x-forwarded-proto", HeaderValue::from_static(state.scheme));
    if has_upgrade {
        mark_websocket(&mut parts.headers);
    }

    let Ok(Ok(socket)) = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)),
    )
    .await
    else {
        return StatusCode::BAD_GATEWAY.into_response();
    };
    let Ok((mut sender, connection)) =
        hyper::client::conn::http1::handshake(TokioIo::new(socket)).await
    else {
        return StatusCode::BAD_GATEWAY.into_response();
    };
    tokio::spawn(async move {
        if let Err(error) = connection.with_upgrades().await {
            tracing::debug!(%error, "Local proxy upstream disconnected");
        }
    });
    let Ok(mut upstream) = sender.send_request(Request::from_parts(parts, body)).await else {
        return StatusCode::BAD_GATEWAY.into_response();
    };
    if upstream.status() == StatusCode::SWITCHING_PROTOCOLS {
        let Some(downstream) = downstream.filter(|_| websocket(upstream.headers())) else {
            return StatusCode::BAD_GATEWAY.into_response();
        };
        if !upstream.headers().contains_key("sec-websocket-accept") {
            return StatusCode::BAD_GATEWAY.into_response();
        }
        let upstream_upgrade = hyper::upgrade::on(&mut upstream);
        tokio::spawn(async move {
            let pair = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::try_join!(downstream, upstream_upgrade)
            })
            .await;
            if let Ok(Ok((front, back))) = pair {
                let _ = tokio::io::copy_bidirectional(
                    &mut TokioIo::new(front),
                    &mut TokioIo::new(back),
                )
                .await;
            }
        });
        let (mut parts, _) = upstream.into_parts();
        sanitize(&mut parts.headers);
        parts.headers.remove("content-length");
        mark_websocket(&mut parts.headers);
        return Response::from_parts(parts, Body::empty());
    }

    let (mut parts, body) = upstream.into_parts();
    sanitize(&mut parts.headers);
    Response::from_parts(parts, Body::new(body))
}

fn sanitize(headers: &mut HeaderMap) {
    let dynamic: Vec<axum::http::HeaderName> = connection_fields(headers)
        .filter_map(|name| name.parse().ok())
        .collect();
    for name in dynamic {
        headers.remove(name);
    }
    let forwarded: Vec<_> = headers
        .keys()
        .filter(|name| name.as_str().starts_with("x-forwarded-"))
        .cloned()
        .collect();
    for name in forwarded {
        headers.remove(name);
    }
    for name in [
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
        "forwarded",
        "x-real-ip",
    ] {
        headers.remove(name);
    }
}
