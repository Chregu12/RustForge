//! OpenTelemetry tracing with OTLP/gRPC export.

use std::sync::Mutex;
use std::time::Duration;

use crate::config::{ObservabilityConfig, OtelConfig};
use anyhow::{ensure, Context, Result};
use opentelemetry::{global, trace::TracerProvider};
use opentelemetry_otlp::{
    tonic_types::transport::ClientTlsConfig, SpanExporter, WithExportConfig, WithTonicConfig,
};
use opentelemetry_sdk::{
    error::OTelSdkError,
    trace::{BatchConfigBuilder, BatchSpanProcessor, Sampler, SdkTracerProvider},
    Resource,
};
use tracing::info;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter, Registry};

// Own only the provider installed by this crate. Never shut down a caller's
// existing provider when subscriber installation fails or tracing is disabled.
static PROVIDER: Mutex<Option<SdkTracerProvider>> = Mutex::new(None);

fn build_exporter(config: &OtelConfig) -> Result<SpanExporter> {
    let endpoint: http::Uri = config.endpoint.parse().context("Invalid OTLP endpoint")?;
    let https = endpoint.scheme_str() == Some("https");
    ensure!(
        endpoint.host().is_some() && (https || endpoint.scheme_str() == Some("http")),
        "Use an HTTP or HTTPS URL for the OTLP endpoint"
    );
    ensure!(
        !config.use_tls || https,
        "OTLP TLS requires an HTTPS endpoint"
    );
    ensure!(config.timeout_seconds > 0, "OTLP timeout must be positive");
    let mut exporter = SpanExporter::builder()
        .with_tonic()
        .with_endpoint(config.endpoint.clone())
        .with_timeout(Duration::from_secs(config.timeout_seconds));
    if https {
        exporter = exporter.with_tls_config(ClientTlsConfig::new().with_webpki_roots());
    }
    exporter.build().context("Failed to configure OTLP export")
}

/// Install a subscriber and a batch OTLP/gRPC exporter once per process.
/// Call inside a Tokio runtime. Flush spans with [`shutdown_telemetry`] before
/// stopping that runtime. The first successful initialization owns the settings.
pub fn init_telemetry(config: &OtelConfig) -> Result<()> {
    install(&ObservabilityConfig {
        otel: config.clone(),
        ..ObservabilityConfig::from_env()
    })
}

pub(crate) fn install(settings: &ObservabilityConfig) -> Result<()> {
    let config = &settings.otel;
    let mut installed = PROVIDER
        .lock()
        .map_err(|_| anyhow::anyhow!("Telemetry initialization lock poisoned"))?;
    if installed.is_some() {
        return Ok(());
    }
    tokio::runtime::Handle::try_current().context("OTLP requires a Tokio runtime")?;
    ensure!(
        config.sample_rate.is_finite(),
        "OTLP sample rate must be finite"
    );
    let sample_rate = config.sample_rate.clamp(0.0, 1.0);
    let batch_settings = &config.batch_config;
    ensure!(
        batch_settings.scheduled_delay_millis > 0
            && batch_settings.max_export_batch_size > 0
            && batch_settings.max_export_batch_size <= batch_settings.max_queue_size,
        "OTLP batch size and delay must be positive and the batch must fit the queue"
    );
    let batch = BatchConfigBuilder::default()
        .with_max_queue_size(batch_settings.max_queue_size)
        .with_scheduled_delay(Duration::from_millis(batch_settings.scheduled_delay_millis))
        .with_max_export_batch_size(batch_settings.max_export_batch_size)
        .build();
    let processor = BatchSpanProcessor::builder(build_exporter(config)?)
        .with_batch_config(batch)
        .build();
    let resource = Resource::builder()
        .with_service_name(settings.service_name.clone())
        .with_attribute(opentelemetry::KeyValue::new(
            "deployment.environment.name",
            settings.environment.clone(),
        ))
        .build();
    let provider = SdkTracerProvider::builder()
        .with_sampler(Sampler::ParentBased(Box::new(Sampler::TraceIdRatioBased(
            sample_rate,
        ))))
        .with_resource(resource)
        .with_span_processor(processor)
        .build();
    let tracer = provider.tracer("rustforge");
    let subscriber = Registry::default()
        .with(EnvFilter::try_new(&settings.log_level).unwrap_or_else(|_| EnvFilter::new("info")))
        .with(tracing_opentelemetry::layer().with_tracer(tracer));
    if settings.log_json {
        subscriber
            .with(tracing_subscriber::fmt::layer().json())
            .try_init()
    } else {
        subscriber.with(tracing_subscriber::fmt::layer()).try_init()
    }
    .context("Failed to install OpenTelemetry tracing subscriber")?;
    global::set_tracer_provider(provider.clone());
    *installed = Some(provider);
    info!(sample_rate, "OpenTelemetry OTLP tracing pipeline installed");
    Ok(())
}

/// Flush the batch processor without blocking the runtime driving the gRPC channel.
/// Repeated calls are safe. The global subscriber remains installed after shutdown.
pub async fn shutdown_telemetry() -> Result<()> {
    let provider = PROVIDER
        .lock()
        .map_err(|_| anyhow::anyhow!("Telemetry initialization lock poisoned"))?
        .clone();
    let Some(provider) = provider else {
        return Ok(());
    };
    match tokio::task::spawn_blocking(move || provider.shutdown()).await? {
        Ok(()) | Err(OTelSdkError::AlreadyShutdown) => Ok(()),
        Err(error) => Err(error.into()),
    }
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
