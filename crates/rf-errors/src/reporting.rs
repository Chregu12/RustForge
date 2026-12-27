//! Error reporting integration
//!
//! Provides error reporting to external services like Sentry with
//! configurable error levels and context attachment.

use crate::context::ErrorContext;
use crate::error::RustForgeError;
use async_trait::async_trait;
#[cfg(feature = "sentry-integration")]
use std::sync::Arc;

/// Error reporter trait
///
/// Implement this trait to create custom error reporters.
#[async_trait]
pub trait ErrorReporter: Send + Sync {
    /// Report an error
    async fn report(&self, error: &RustForgeError, context: &ErrorContext);

    /// Report an error synchronously (if supported)
    fn report_sync(&self, error: &RustForgeError, context: &ErrorContext);

    /// Check if this reporter should report the given error
    fn should_report(&self, error: &RustForgeError) -> bool;
}

/// Error level for filtering which errors to report
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorLevel {
    /// Only report critical errors
    Critical,
    /// Report errors and above
    Error,
    /// Report warnings and above
    Warning,
    /// Report all including debug
    Debug,
}

impl ErrorLevel {
    /// Check if we should report based on error status code
    pub fn should_report_status(&self, status_code: u16) -> bool {
        match self {
            Self::Critical => status_code >= 500,
            Self::Error => status_code >= 400,
            Self::Warning => status_code >= 300,
            Self::Debug => true,
        }
    }
}

/// Sentry error reporter
#[cfg(feature = "sentry-integration")]
pub struct SentryReporter {
    dsn: String,
    environment: String,
    release: Option<String>,
    level: ErrorLevel,
    client: std::sync::OnceLock<sentry::Client>,
}

#[cfg(feature = "sentry-integration")]
impl SentryReporter {
    /// Create a new Sentry reporter
    pub fn new(dsn: impl Into<String>, environment: impl Into<String>) -> Self {
        let dsn = dsn.into();
        let environment = environment.into();

        Self {
            dsn,
            environment,
            release: None,
            level: ErrorLevel::Error,
            client: std::sync::OnceLock::new(),
        }
    }

    /// Set release version
    pub fn with_release(mut self, release: impl Into<String>) -> Self {
        self.release = Some(release.into());
        self
    }

    /// Set minimum error level to report
    pub fn with_level(mut self, level: ErrorLevel) -> Self {
        self.level = level;
        self
    }

    /// Start the reporter's dedicated ML-KEM transport. No global SDK client is installed.
    pub fn init(&self) -> Result<(), &'static str> {
        if self.client.get().is_some() {
            return Ok(());
        }
        let dsn: sentry::types::Dsn = self.dsn.parse().map_err(|_| "invalid Sentry DSN")?;
        let transport = Arc::new(PqSentryTransport::new(&dsn)?);
        let options = sentry::ClientOptions {
            dsn: Some(dsn),
            environment: Some(self.environment.clone().into()),
            release: self.release.clone().map(Into::into),
            default_integrations: false,
            send_default_pii: false,
            transport: Some(Arc::new(transport)),
            ..Default::default()
        };
        let _ = self.client.set(sentry::Client::from(options));
        Ok(())
    }

    /// Wait for already queued reports to be attempted.
    pub fn flush(&self, timeout: std::time::Duration) -> bool {
        self.client
            .get()
            .is_some_and(|client| client.flush(Some(timeout)))
    }
}

#[cfg(feature = "sentry-integration")]
#[async_trait]
impl ErrorReporter for SentryReporter {
    async fn report(&self, error: &RustForgeError, context: &ErrorContext) {
        self.report_sync(error, context);
    }

    fn report_sync(&self, error: &RustForgeError, context: &ErrorContext) {
        if !self.should_report(error) {
            return;
        }
        let Some(client) = self.client.get() else {
            tracing::warn!("Sentry reporter needs initialization");
            return;
        };
        let mut event = sentry::protocol::Event {
            message: Some(format!("RustForge HTTP {}", error.status_code())),
            level: match error.status_code() {
                500..=599 => sentry::Level::Error,
                400..=499 => sentry::Level::Warning,
                _ => sentry::Level::Info,
            },
            ..Default::default()
        };
        if let Ok(id) = uuid::Uuid::parse_str(&context.error_id) {
            event.tags.insert("error_id".into(), id.to_string());
        }
        client.capture_event(event, None);
    }

    fn should_report(&self, error: &RustForgeError) -> bool {
        self.level.should_report_status(error.status_code())
    }
}

#[cfg(feature = "sentry-integration")]
enum SentryWork {
    Envelope(Box<sentry::Envelope>),
    Flush(std::sync::mpsc::Sender<()>),
}

#[cfg(feature = "sentry-integration")]
struct PqSentryTransport(std::sync::mpsc::SyncSender<SentryWork>);

#[cfg(feature = "sentry-integration")]
impl PqSentryTransport {
    fn new(dsn: &sentry::types::Dsn) -> Result<Self, &'static str> {
        let endpoint = dsn.envelope_api_url();
        let client = rf_tls::http_client_builder_for(&endpoint)
            .map_err(|_| "invalid Sentry transport configuration")?
            .no_proxy()
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .map_err(|_| "could not build Sentry transport")?;
        let auth = format!("Sentry sentry_version=7, sentry_key={}", dsn.public_key());
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| "could not start Sentry runtime")?;
        let (sender, receiver) = std::sync::mpsc::sync_channel(32);
        std::thread::Builder::new()
            .name("rf-sentry".into())
            .spawn(move || {
                while let Ok(work) = receiver.recv() {
                    match work {
                        SentryWork::Envelope(envelope) => {
                            let mut body = Vec::new();
                            if envelope.to_writer(&mut body).is_ok() {
                                let result = runtime.block_on(async {
                                    client
                                        .post(endpoint.clone())
                                        .header("x-sentry-auth", &auth)
                                        .header("content-type", "application/x-sentry-envelope")
                                        .body(body)
                                        .send()
                                        .await
                                });
                                if !result.is_ok_and(|response| response.status().is_success()) {
                                    tracing::warn!("Sentry envelope delivery failed");
                                }
                            }
                        }
                        SentryWork::Flush(ack) => {
                            let _ = ack.send(());
                        }
                    }
                }
            })
            .map_err(|_| "could not spawn Sentry worker")?;
        Ok(Self(sender))
    }
}

#[cfg(feature = "sentry-integration")]
impl sentry::Transport for PqSentryTransport {
    fn send_envelope(&self, envelope: sentry::Envelope) {
        if self
            .0
            .try_send(SentryWork::Envelope(Box::new(envelope)))
            .is_err()
        {
            tracing::warn!("Sentry envelope queue unavailable");
        }
    }

    fn flush(&self, timeout: std::time::Duration) -> bool {
        let (ack, wait) = std::sync::mpsc::channel();
        self.0.try_send(SentryWork::Flush(ack)).is_ok() && wait.recv_timeout(timeout).is_ok()
    }
}

/// Logging error reporter (uses tracing)
pub struct LoggingReporter {
    level: ErrorLevel,
}

impl LoggingReporter {
    /// Create a new logging reporter
    pub fn new() -> Self {
        Self {
            level: ErrorLevel::Error,
        }
    }

    /// Set minimum error level to report
    pub fn with_level(mut self, level: ErrorLevel) -> Self {
        self.level = level;
        self
    }
}

impl Default for LoggingReporter {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ErrorReporter for LoggingReporter {
    async fn report(&self, error: &RustForgeError, context: &ErrorContext) {
        self.report_sync(error, context);
    }

    fn report_sync(&self, error: &RustForgeError, context: &ErrorContext) {
        if !self.should_report(error) {
            return;
        }

        let error_id = uuid::Uuid::parse_str(&context.error_id).ok();
        let status = error.status_code();
        let code = error.code().code();
        match status {
            500..=599 => tracing::error!(?error_id, code, status, "Request failed"),
            400..=499 => tracing::warn!(?error_id, code, status, "Request failed"),
            _ => tracing::info!(?error_id, code, status, "Error reported"),
        }
    }

    fn should_report(&self, error: &RustForgeError) -> bool {
        self.level.should_report_status(error.status_code())
    }
}

/// Multiple reporters aggregator
pub struct MultiReporter {
    reporters: Vec<Box<dyn ErrorReporter>>,
}

impl MultiReporter {
    /// Create a new multi-reporter
    pub fn new() -> Self {
        Self {
            reporters: Vec::new(),
        }
    }

    /// Add a reporter
    pub fn add_reporter(mut self, reporter: Box<dyn ErrorReporter>) -> Self {
        self.reporters.push(reporter);
        self
    }
}

impl Default for MultiReporter {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ErrorReporter for MultiReporter {
    async fn report(&self, error: &RustForgeError, context: &ErrorContext) {
        for reporter in &self.reporters {
            reporter.report(error, context).await;
        }
    }

    fn report_sync(&self, error: &RustForgeError, context: &ErrorContext) {
        for reporter in &self.reporters {
            reporter.report_sync(error, context);
        }
    }

    fn should_report(&self, error: &RustForgeError) -> bool {
        // Report if at least one reporter wants to report
        self.reporters.iter().any(|r| r.should_report(error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::DatabaseError;

    #[test]
    fn test_error_level_should_report() {
        assert!(ErrorLevel::Critical.should_report_status(500));
        assert!(!ErrorLevel::Critical.should_report_status(404));

        assert!(ErrorLevel::Error.should_report_status(404));
        assert!(ErrorLevel::Error.should_report_status(500));
        assert!(!ErrorLevel::Error.should_report_status(301));

        assert!(ErrorLevel::Warning.should_report_status(301));
        assert!(ErrorLevel::Debug.should_report_status(200));
    }

    #[tokio::test]
    async fn test_logging_reporter() {
        let reporter = LoggingReporter::new();

        let db_err = DatabaseError::connection("localhost", "db", "user");
        let err = RustForgeError::Database(db_err);
        let ctx = ErrorContext::new();

        // Should not panic
        reporter.report(&err, &ctx).await;
    }

    #[tokio::test]
    async fn test_logging_reporter_should_report() {
        let reporter = LoggingReporter::new().with_level(ErrorLevel::Critical);

        let db_err = DatabaseError::connection("localhost", "db", "user");
        let err = RustForgeError::Database(db_err);

        assert!(reporter.should_report(&err)); // 500 error
    }

    #[tokio::test]
    async fn test_multi_reporter() {
        let reporter = MultiReporter::new().add_reporter(Box::new(LoggingReporter::new()));

        let db_err = DatabaseError::connection("localhost", "db", "user");
        let err = RustForgeError::Database(db_err);
        let ctx = ErrorContext::new();

        // Should not panic
        reporter.report(&err, &ctx).await;
    }

    #[cfg(feature = "sentry-integration")]
    #[test]
    fn test_sentry_reporter_creation() {
        let reporter = SentryReporter::new("https://key@sentry.io/project", "production")
            .with_release("1.0.0")
            .with_level(ErrorLevel::Error);

        assert_eq!(reporter.environment, "production");
        assert_eq!(reporter.release, Some("1.0.0".to_string()));
    }

    #[cfg(feature = "sentry-integration")]
    #[test]
    fn sentry_transport_delivers_only_public_fields_without_global_provider() {
        use std::{
            io::{BufRead, BufReader, Read, Write},
            net::TcpListener,
            time::Duration,
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let worker = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(&mut socket);
            let mut headers = String::new();
            loop {
                let mut line = String::new();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                headers.push_str(&line.to_ascii_lowercase());
            }
            assert!(headers.starts_with("post /api/123/envelope/ "));
            assert!(headers.contains("sentry_key=fixture"));
            let length: usize = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length: "))
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .unwrap();
            String::from_utf8(body).unwrap()
        });
        let absent = SentryReporter::new("", "local");
        assert!(absent.init().is_err());
        assert!(!absent.flush(Duration::ZERO));

        let selected = rf_tls::rustls::crypto::CryptoProvider::get_default().map(Arc::as_ptr);
        let reporter = SentryReporter::new(format!("http://fixture@{address}/123"), "local");
        reporter.init().unwrap();
        let error = RustForgeError::Database(DatabaseError::connection(
            "private.example",
            "secret-db",
            "private-user",
        ));
        let context = ErrorContext::new().with_value("include-never", "secret-value");
        reporter.report_sync(&error, &context);
        assert!(reporter.flush(Duration::from_secs(5)));
        let body = worker.join().unwrap();
        assert!(body.contains("RustForge HTTP 500"));
        assert!(body.contains(&context.error_id));
        for secret in [
            "secret-db",
            "private-user",
            "secret-value",
            "private.example",
        ] {
            assert!(!body.contains(secret));
        }
        assert_eq!(
            rf_tls::rustls::crypto::CryptoProvider::get_default().map(Arc::as_ptr),
            selected
        );
    }
}
