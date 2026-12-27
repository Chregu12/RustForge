//! Per-application, named structured logging channels.
use crate::Log;
use rf_core::{current_trace_id, redact_fields, Context};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    future::Future,
    io::{self, Write},
    path::Path,
    sync::{Arc, Mutex},
};

/// Severity in increasing order of urgency.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Debug,
    Info,
    Notice,
    Warning,
    Error,
    Critical,
    Alert,
    Emergency,
}

/// Newline-delimited JSON file records and custom channel input.
#[derive(Serialize, Debug, Clone)]
pub struct LogRecord {
    pub timestamp: chrono::DateTime<chrono::Utc>,
    pub severity: Severity,
    pub message: String,
    pub context: BTreeMap<String, Value>,
    pub trace_id: Option<uuid::Uuid>,
}

type Sink = Arc<dyn Fn(&LogRecord) -> io::Result<()> + Send + Sync>;

#[derive(Clone)]
struct Channel {
    threshold: Severity,
    write: Sink,
}

/// Register channels once at startup. Clones share writers, and the active
/// default stack is isolated to the current request or worker future.
#[derive(Clone, Default)]
pub struct LogChannels {
    channels: BTreeMap<String, Channel>,
    defaults: Vec<String>,
}

tokio::task_local! {
    static ACTIVE: LogChannels;
}

impl LogChannels {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a writer. Until an explicit default stack is selected, the first
    /// registered channel receives ordinary calls such as `Log::info`.
    pub fn channel(
        mut self,
        name: impl Into<String>,
        threshold: Severity,
        write: impl Fn(&LogRecord) -> io::Result<()> + Send + Sync + 'static,
    ) -> io::Result<Self> {
        let name = name.into();
        if name.trim().is_empty() || self.channels.contains_key(&name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid or duplicate log channel",
            ));
        }
        if self.defaults.is_empty() {
            self.defaults.push(name.clone());
        }
        self.channels.insert(
            name,
            Channel {
                threshold,
                write: Arc::new(write),
            },
        );
        Ok(self)
    }

    /// A shared writer holding its mutex for one entire JSON record.
    pub fn writer(
        self,
        name: impl Into<String>,
        threshold: Severity,
        writer: impl Write + Send + 'static,
    ) -> io::Result<Self> {
        let writer = Mutex::new(writer);
        self.channel(name, threshold, move |record| {
            let mut line = serde_json::to_vec(record)?;
            line.push(b'\n');
            let mut writer = writer
                .lock()
                .map_err(|_| io::Error::other("log writer unavailable"))?;
            writer.write_all(&line)?;
            writer.flush()
        })
    }

    pub fn file(
        self,
        name: impl Into<String>,
        threshold: Severity,
        path: impl AsRef<Path>,
    ) -> io::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        self.writer(name, threshold, file)
    }

    /// A daily rotating JSON log with a finite file retention limit.
    pub fn daily(
        self,
        name: impl Into<String>,
        threshold: Severity,
        directory: impl AsRef<Path>,
        prefix: &str,
        keep: std::num::NonZeroUsize,
    ) -> io::Result<Self> {
        use tracing_appender::rolling::{RollingFileAppender, Rotation};
        if prefix.is_empty() || prefix.contains(['/', '\\']) || matches!(prefix, "." | "..") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid log prefix",
            ));
        }
        let writer = RollingFileAppender::builder()
            .rotation(Rotation::DAILY)
            .filename_prefix(prefix)
            .filename_suffix("jsonl")
            .max_log_files(keep.get())
            .build(directory)
            .map_err(io::Error::other)?;
        self.writer(name, threshold, writer)
    }

    pub fn default_stack(mut self, names: &[&str]) -> io::Result<Self> {
        let names = unique(names);
        self.validate(&names)?;
        self.defaults = names;
        Ok(self)
    }

    fn validate(&self, names: &[String]) -> io::Result<()> {
        if names.is_empty() || names.iter().any(|name| !self.channels.contains_key(name)) {
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unknown or empty log channel stack",
            ))
        } else {
            Ok(())
        }
    }

    /// Select these channels for the given future, restoring the previous
    /// channels on completion, cancellation or panic.
    pub async fn scope<F: Future>(self, future: F) -> F::Output {
        ACTIVE.scope(self, future).await
    }

    fn dispatch(&self, names: &[String], record: &LogRecord) -> io::Result<()> {
        self.validate(names)?;
        let mut failure = None;
        for name in names {
            let channel = &self.channels[name];
            if record.severity >= channel.threshold {
                if let Err(error) = (channel.write)(record) {
                    failure.get_or_insert(error);
                }
            }
        }
        failure.map_or(Ok(()), Err)
    }
}

fn unique(names: &[&str]) -> Vec<String> {
    let mut stack = Vec::new();
    for name in names {
        if !stack.iter().any(|existing| existing == name) {
            stack.push((*name).to_owned());
        }
    }
    stack
}

/// A selected channel stack with per-message context.
#[derive(Default)]
pub struct Logger {
    stack: Option<Vec<String>>,
    fields: BTreeMap<String, Value>,
}

impl Logger {
    /// Ordinary messages are text, so keep untrusted or sensitive values in
    /// structured fields. Known credential fields are redacted recursively.
    pub fn field(mut self, name: impl Into<String>, value: impl Into<Value>) -> Self {
        self.fields.insert(name.into(), value.into());
        self
    }

    /// Try every eligible writer even if an earlier writer fails.
    pub fn log(self, severity: Severity, message: impl Into<String>) -> io::Result<()> {
        let mut context = Context::all();
        let mut fields = Value::Object(self.fields.into_iter().collect());
        redact_fields(&mut fields);
        if let Value::Object(fields) = fields {
            context.extend(fields);
        }
        let record = LogRecord {
            timestamp: chrono::Utc::now(),
            trace_id: current_trace_id(),
            severity,
            message: message.into(),
            context,
        };
        if let Ok(result) = ACTIVE.try_with(|channels| {
            channels.dispatch(self.stack.as_ref().unwrap_or(&channels.defaults), &record)
        }) {
            return result;
        }
        if self.stack.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "no application log channels in scope",
            ));
        }
        match severity {
            Severity::Debug => {
                tracing::debug!(?severity, fields = ?record.context, "{}", record.message)
            }
            Severity::Info | Severity::Notice => {
                tracing::info!(?severity, fields = ?record.context, "{}", record.message)
            }
            Severity::Warning => {
                tracing::warn!(?severity, fields = ?record.context, "{}", record.message)
            }
            _ => tracing::error!(?severity, fields = ?record.context, "{}", record.message),
        }
        Ok(())
    }

    pub fn info(self, message: impl Into<String>) -> io::Result<()> {
        self.log(Severity::Info, message)
    }
    pub fn warning(self, message: impl Into<String>) -> io::Result<()> {
        self.log(Severity::Warning, message)
    }
    pub fn error(self, message: impl Into<String>) -> io::Result<()> {
        self.log(Severity::Error, message)
    }
}

impl Log {
    pub fn channel(name: &str) -> Logger {
        Self::stack(&[name])
    }

    pub fn stack(names: &[&str]) -> Logger {
        Logger {
            stack: Some(unique(names)),
            ..Logger::default()
        }
    }

    pub fn field(name: impl Into<String>, value: impl Into<Value>) -> Logger {
        Logger::default().field(name, value)
    }

    pub fn log(level: Severity, message: &str) -> io::Result<()> {
        Logger::default().log(level, message)
    }
}
