//! OpenTelemetry trace export over OTLP/gRPC.

use std::{
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

use crate::config::OtelConfig;
use anyhow::{ensure, Context, Result};
use hyper_util::rt::TokioIo;
use opentelemetry::{global, trace::TracerProvider};
use opentelemetry_otlp::{SpanExporter, WithExportConfig, WithTonicConfig};
use opentelemetry_sdk::{
    error::OTelSdkError,
    trace::{BatchConfigBuilder, BatchSpanProcessor, Sampler, SdkTracerProvider},
    Resource,
};
use rf_tls::rustls::{pki_types::ServerName, RootCertStore};
use tokio_rustls::TlsConnector;
use tonic::transport::{Channel, Endpoint};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter, Registry};

static PROVIDER: OnceLock<SdkTracerProvider> = OnceLock::new();
static INSTALL: Mutex<()> = Mutex::new(());

/// Install a process-wide OTLP exporter and tracing subscriber once.
///
/// Call from a Tokio runtime before accepting traffic. A failed installation
/// can be retried. Shutdown is terminal for this process.
pub fn init_telemetry(config: &OtelConfig) -> Result<()> {
    init_with_roots(config, rf_tls::webpki_roots())
}

/// Use an explicit PEM trust bundle for a private OTLP collector.
pub fn init_telemetry_with_private_roots(config: &OtelConfig, pem: &[u8]) -> Result<()> {
    if !config.enabled {
        return Ok(());
    }
    let roots = rf_tls::roots_from_pem(pem).context("Invalid OTLP private trust roots")?;
    init_with_roots(config, roots)
}

fn init_with_roots(config: &OtelConfig, roots: RootCertStore) -> Result<()> {
    if !config.enabled {
        return Ok(());
    }
    let _guard = INSTALL
        .lock()
        .map_err(|_| anyhow::anyhow!("Telemetry installation lock poisoned"))?;
    if PROVIDER.get().is_none() {
        let provider = install_provider(config, roots)?;
        let _ = PROVIDER.set(provider);
    }
    Ok(())
}

fn collector_channel(config: &OtelConfig, roots: RootCertStore) -> Result<Channel> {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    let origin: http::Uri = config.endpoint.parse().context("Invalid OTLP endpoint")?;
    let https = origin.scheme_str() == Some("https");
    let authority = origin
        .authority()
        .context("OTLP endpoint requires an authority")?;
    ensure!(
        matches!(origin.scheme_str(), Some("http" | "https"))
            && !authority.as_str().contains('@')
            && origin.query().is_none()
            && matches!(origin.path(), "/" | ""),
        "Expected an HTTP(S) origin without credentials, query, or path"
    );
    ensure!(
        !config.use_tls || https,
        "OTLP TLS requires an HTTPS endpoint"
    );
    ensure!(
        authority.as_str() == authority.host() || authority.port_u16().is_some(),
        "Invalid OTLP endpoint port"
    );
    let host = authority.host().trim_matches(['[', ']']).to_owned();
    let port = authority.port_u16().unwrap_or(if https { 443 } else { 80 });
    ensure!(port > 0, "OTLP endpoint port must be positive");
    let timeout = Duration::from_secs(config.timeout_seconds);
    if !https {
        let ip = if host.eq_ignore_ascii_case("localhost") {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        } else {
            host.parse()
                .context("Plain OTLP requires a loopback host")?
        };
        ensure!(ip.is_loopback(), "Plain OTLP requires a loopback host");
        let socket = SocketAddr::new(ip, port);
        return Ok(Endpoint::from_shared(format!("http://{socket}"))?
            .origin(origin)
            .timeout(timeout)
            .connect_timeout(timeout)
            .connect_lazy());
    }

    let name = ServerName::try_from(host.clone()).context("Invalid OTLP TLS server name")?;
    let mut tls = rf_tls::client_config(Default::default(), roots)?;
    tls.alpn_protocols = vec![b"h2".to_vec()];
    let connector = TlsConnector::from(Arc::new(tls));
    // The custom connector owns TLS. Use a plain internal Tonic URI to avoid
    // a second TLS wrapper, and retain the real HTTPS origin for gRPC.
    let endpoint = Endpoint::from_shared(format!("http://{authority}"))?
        .origin(origin)
        .timeout(timeout)
        .connect_timeout(timeout);
    Ok(
        endpoint.connect_with_connector_lazy(tower::service_fn(move |_| {
            let connector = connector.clone();
            let name = name.clone();
            let host = host.clone();
            async move {
                let tcp = tokio::net::TcpStream::connect((host.as_str(), port)).await?;
                let tls = connector.connect(name, tcp).await?;
                if tls.get_ref().1.alpn_protocol() != Some(b"h2") {
                    return Err(std::io::Error::other(
                        "OTLP collector did not negotiate HTTP/2",
                    ));
                }
                Ok(TokioIo::new(tls))
            }
        })),
    )
}

fn install_provider(config: &OtelConfig, roots: RootCertStore) -> Result<SdkTracerProvider> {
    ensure!(config.sample_rate.is_finite(), "Invalid OTLP sample rate");
    ensure!(config.timeout_seconds > 0, "OTLP timeout must be positive");
    let batch = &config.batch_config;
    ensure!(
        batch.max_queue_size > 0
            && batch.max_export_batch_size > 0
            && batch.scheduled_delay_millis > 0,
        "OTLP batch settings must be positive"
    );
    tokio::runtime::Handle::try_current().context("OTLP export requires a Tokio runtime")?;

    let channel = collector_channel(config, roots)?;
    let exporter = SpanExporter::builder()
        .with_tonic()
        .with_channel(channel)
        .with_timeout(Duration::from_secs(config.timeout_seconds));
    let processor =
        BatchSpanProcessor::builder(exporter.build().context("Cannot build OTLP exporter")?)
            .with_batch_config(
                BatchConfigBuilder::default()
                    .with_max_queue_size(batch.max_queue_size)
                    .with_max_export_batch_size(batch.max_export_batch_size)
                    .with_scheduled_delay(Duration::from_millis(batch.scheduled_delay_millis))
                    .build(),
            )
            .build();
    let service = std::env::var("OTEL_SERVICE_NAME").unwrap_or_else(|_| "rustforge".to_owned());
    let provider = SdkTracerProvider::builder()
        .with_sampler(Sampler::ParentBased(Box::new(Sampler::TraceIdRatioBased(
            config.sample_rate.clamp(0.0, 1.0),
        ))))
        .with_resource(Resource::builder().with_service_name(service).build())
        .with_span_processor(processor)
        .build();
    let layer = tracing_opentelemetry::layer().with_tracer(provider.tracer("rustforge"));
    let env_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    Registry::default()
        .with(env_filter)
        .with(layer)
        .with(tracing_subscriber::fmt::layer())
        .try_init()
        .context("Failed to install OpenTelemetry tracing subscriber")?;
    global::set_tracer_provider(provider.clone());
    Ok(provider)
}

/// Flush this process's spans without blocking the Tokio executor that runs gRPC.
pub async fn shutdown_telemetry() -> Result<()> {
    if let Some(provider) = PROVIDER.get() {
        match tokio::task::spawn_blocking(|| provider.shutdown()).await? {
            Ok(()) | Err(OTelSdkError::AlreadyShutdown) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

/// Initialize tracing subscriber with OpenTelemetry layer
pub fn init_tracing_subscriber(env_filter: &str, json_format: bool) -> Result<()> {
    let filter = EnvFilter::try_new(env_filter).unwrap_or_else(|_| EnvFilter::new("info"));

    if json_format {
        Registry::default()
            .with(filter)
            .with(tracing_subscriber::fmt::layer().json())
            .try_init()
            .context("Failed to initialize tracing subscriber")?;
    } else {
        Registry::default()
            .with(filter)
            .with(tracing_subscriber::fmt::layer())
            .try_init()
            .context("Failed to initialize tracing subscriber")?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_telemetry_config() {
        let config = OtelConfig {
            enabled: true,
            endpoint: "http://localhost:4317".to_string(),
            use_tls: false,
            sample_rate: 1.0,
            timeout_seconds: 10,
            batch_config: Default::default(),
        };

        assert_eq!(config.endpoint, "http://localhost:4317");
        assert_eq!(config.sample_rate, 1.0);
    }
}

#[cfg(test)]
#[path = "telemetry_transport_tests.rs"]
mod transport_tests;
