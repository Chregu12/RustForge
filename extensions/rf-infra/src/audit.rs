use anyhow::Result;
use jiff::Timestamp;
use rf_plugins::{audit_arguments, CommandResult, CommandStatus, ExecutionOptions, ResponseFormat};
use serde::{Serialize, Serializer};
use serde_json::Value;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Clone, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum AuditOutcome {
    Success {
        status: CommandStatus,
        #[serde(skip_serializing)]
        message: Option<String>,
        #[serde(skip_serializing)]
        data: Option<Value>,
    },
    Error {
        #[serde(serialize_with = "hide_error")]
        error: String,
    },
}

#[derive(Clone, Serialize)]
pub struct AuditRecord {
    pub timestamp: Timestamp,
    pub command: String,
    #[serde(serialize_with = "safe_args")]
    pub args: Vec<String>,
    pub format: ResponseFormat,
    pub options: ExecutionOptions,
    #[serde(flatten)]
    pub outcome: AuditOutcome,
}

fn safe_args<S: Serializer>(args: &[String], serializer: S) -> Result<S::Ok, S::Error> {
    audit_arguments(args).serialize(serializer)
}

fn hide_error<S: Serializer>(_: &str, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str("[redacted]")
}

impl std::fmt::Debug for AuditOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Success { status, .. } => f
                .debug_struct("Success")
                .field("status", status)
                .finish_non_exhaustive(),
            Self::Error { .. } => f.write_str("Error([redacted])"),
        }
    }
}

impl std::fmt::Debug for AuditRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuditRecord")
            .field("command", &self.command)
            .field("args", &audit_arguments(&self.args))
            .field("outcome", &self.outcome)
            .finish_non_exhaustive()
    }
}

impl AuditRecord {
    pub fn from_success(
        command: impl Into<String>,
        args: Vec<String>,
        format: ResponseFormat,
        options: ExecutionOptions,
        result: &CommandResult,
    ) -> Self {
        Self {
            timestamp: Timestamp::now(),
            command: command.into(),
            args: audit_arguments(&args),
            format,
            options,
            outcome: AuditOutcome::Success {
                status: result.status.clone(),
                message: None,
                data: None,
            },
        }
    }

    pub fn from_error(
        command: impl Into<String>,
        args: Vec<String>,
        format: ResponseFormat,
        options: ExecutionOptions,
        _error: impl Into<String>,
    ) -> Self {
        Self {
            timestamp: Timestamp::now(),
            command: command.into(),
            args: audit_arguments(&args),
            format,
            options,
            outcome: AuditOutcome::Error {
                error: "[redacted]".into(),
            },
        }
    }
}

#[derive(Clone, Debug)]
pub struct JsonlAuditLogger {
    path: PathBuf,
}

impl JsonlAuditLogger {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn log(&self, record: &AuditRecord) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }

        let mut serialized = serde_json::to_vec(record)?;
        serialized.push(b'\n');
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(&self.path)?.write_all(&serialized)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn serialization_and_debug_hide_secrets_even_after_public_fields_are_reassigned() {
        let dir = tempfile::tempdir().unwrap();
        let logger = JsonlAuditLogger::new(dir.path().join("private/log.jsonl"));
        let secret = "private-fixture-value";
        let args = vec![
            "--db-password".into(),
            secret.into(),
            format!("--root-password={secret}"),
            format!("--custom={secret}"),
        ];
        let result = CommandResult::success(secret).with_data(json!({ "token":secret }));
        let mut success = AuditRecord::from_success(
            "key:generate",
            args.clone(),
            ResponseFormat::Json,
            ExecutionOptions::default(),
            &result,
        );
        let mut failure = AuditRecord::from_error(
            "database:create",
            args.clone(),
            ResponseFormat::Json,
            ExecutionOptions::default(),
            secret,
        );
        for record in [&mut success, &mut failure] {
            assert!(!record.args.iter().any(|arg| arg.contains(secret)));
            record.args = args.clone();
            match &mut record.outcome {
                AuditOutcome::Success { data, message, .. } => {
                    *data = Some(json!({"token": secret}));
                    *message = Some(secret.into());
                }
                AuditOutcome::Error { error } => *error = secret.into(),
            }
            assert!(!format!("{record:?}").contains(secret));
            logger.log(record).unwrap();
        }
        let contents = std::fs::read_to_string(logger.path()).unwrap();
        assert!(!contents.contains(secret));
        let records: Vec<Value> = contents
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["status"], "success");
        assert_eq!(records[1]["outcome"], "error");
        assert_eq!(records[1]["args"][2], "--root-password=[redacted]");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(logger.path())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o077,
                0
            );
        }
    }
}
