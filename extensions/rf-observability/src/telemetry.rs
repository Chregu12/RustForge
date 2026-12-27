//! OpenTelemetry trace export over OTLP/gRPC.

use std::time::Duration;

use crate::config::OtelConfig;
use anyhow::{ensure, Context, Result};
use once_cell::sync::OnceCell;
use opentelemetry::{global, trace::TracerProvider};
use opentelemetry_otlp::{SpanExporter, WithExportConfig, WithTonicConfig};
use opentelemetry_sdk::{
    error::OTelSdkError,
    trace::{BatchConfigBuilder, BatchSpanProcessor, Sampler, SdkTracerProvider},
    Resource,
};
use tonic::transport::ClientTlsConfig;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter, Registry};

static PROVIDER: OnceCell<SdkTracerProvider> = OnceCell::new();

/// Install a process-wide OTLP exporter and tracing subscriber once.
///
/// Call from a Tokio runtime before accepting traffic. A failed installation
/// can be retried. Shutdown is terminal for this process.
pub fn init_telemetry(config: &OtelConfig) -> Result<()> {
    if !config.enabled {
        return Ok(());
    }
    PROVIDER.get_or_try_init(|| install_provider(config))?;
    Ok(())
}

fn install_provider(config: &OtelConfig) -> Result<SdkTracerProvider> {
    let endpoint: http::Uri = config.endpoint.parse().context("Invalid OTLP endpoint")?;
    let https = endpoint.scheme_str() == Some("https");
    ensure!(
        (https || endpoint.scheme_str() == Some("http"))
            && endpoint.host().is_some()
            && !endpoint
                .authority()
                .is_some_and(|a| a.as_str().contains('@')),
        "Expected an HTTP or HTTPS OTLP endpoint without user information"
    );
    ensure!(
        !config.use_tls || https,
        "OTLP TLS requires an HTTPS endpoint"
    );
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

    let mut exporter = SpanExporter::builder()
        .with_tonic()
        .with_endpoint(config.endpoint.clone())
        .with_timeout(Duration::from_secs(config.timeout_seconds));
    if https {
        exporter = exporter.with_tls_config(ClientTlsConfig::new().with_webpki_roots());
    }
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
