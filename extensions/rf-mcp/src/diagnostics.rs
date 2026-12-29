//! Explicitly configured, read-only diagnostics for local Boost servers.

use std::{
    io::Read,
    path::{Path, PathBuf},
    time::Duration,
};

use serde_json::{json, Value};
use sqlx::{
    sqlite::{SqliteConnectOptions, SqlitePoolOptions},
    SqlitePool,
};

use crate::{McpError, McpResult, McpServer, ToolBuilder};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_BROWSER_RESPONSE: usize = 131_072;

/// Local diagnostic sources. The application selects the database, tables
/// and browser endpoint before any tool enters the MCP catalog.
#[derive(Default)]
pub struct Diagnostics {
    database: Option<(SqlitePool, Vec<String>)>,
    browser: Option<(reqwest::Client, reqwest::Url)>,
    browser_log: Option<PathBuf>,
    application_log: Option<PathBuf>,
}

impl Diagnostics {
    /// Inspect columns of explicit allowlisted tables. Open an existing file
    /// read-only and return schema metadata without reading application rows.
    pub async fn sqlite(
        mut self,
        path: impl AsRef<Path>,
        allowed_tables: &[&str],
    ) -> McpResult<Self> {
        if allowed_tables.is_empty()
            || allowed_tables.len() > 128
            || allowed_tables.iter().any(|table| !safe_identifier(table))
        {
            return Err(McpError::InvalidInput(
                "invalid SQLite diagnostics table allowlist".into(),
            ));
        }
        let path = path.as_ref().canonicalize()?;
        let pool = SqlitePoolOptions::new()
            .max_connections(2)
            .acquire_timeout(REQUEST_TIMEOUT)
            .connect_with(SqliteConnectOptions::new().filename(path).read_only(true))
            .await
            .map_err(|_| {
                McpError::ExecutionError("could not open diagnostics database read-only".into())
            })?;
        self.database = Some((
            pool,
            allowed_tables
                .iter()
                .map(|table| (*table).to_owned())
                .collect(),
        ));
        Ok(self)
    }

    /// Connect to an explicitly provisioned local Chrome DevTools HTTP
    /// endpoint and expose aggregate target types and version information.
    /// The tool never opens DevTools WebSockets or returns page URLs.
    pub fn browser(mut self, origin: &str) -> McpResult<Self> {
        let url = reqwest::Url::parse(origin)
            .map_err(|_| McpError::InvalidInput("invalid Chrome DevTools origin".into()))?;
        let loopback = url
            .host_str()
            .and_then(|host| {
                host.trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .ok()
            })
            .is_some_and(|address| address.is_loopback());
        if !loopback
            || url.scheme() != "http"
            || url.port().is_none()
            || url.path() != "/"
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(McpError::InvalidInput(
                "Chrome DevTools must use a literal loopback HTTP origin and port".into(),
            ));
        }
        let client = rf_tls::http_client_builder_for(&url)
            .map_err(|_| {
                McpError::Internal("could not initialize browser diagnostics TLS policy".into())
            })?
            .no_proxy()
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|_| McpError::Internal("could not initialize browser diagnostics".into()))?;
        self.browser = Some((client, url));
        Ok(self)
    }

    /// Read a bounded application-exported browser console JSONL snapshot.
    /// Only level counts are exposed. Messages, URLs, and log payloads stay local.
    pub fn browser_log(mut self, path: impl AsRef<Path>) -> McpResult<Self> {
        let path = path.as_ref().canonicalize()?;
        if !path.is_file() {
            return Err(McpError::InvalidInput(
                "browser log must be a regular file".into(),
            ));
        }
        self.browser_log = Some(path);
        Ok(self)
    }

    /// Register an explicit local JSONL application log export. Diagnostic
    /// tools return severity counts and an error event ordinal, never messages.
    pub fn application_log(mut self, path: impl AsRef<Path>) -> McpResult<Self> {
        let path = path.as_ref().canonicalize()?;
        if !path.is_file() {
            return Err(McpError::InvalidInput(
                "application log must be a regular file".into(),
            ));
        }
        self.application_log = Some(path);
        Ok(self)
    }

    pub fn register(self, server: &McpServer) {
        if let Some(log) = self.application_log {
            for (tool, last) in [("read_log_entries", false), ("last_error", true)] {
                let log = log.clone();
                server.tools().register(ToolBuilder::new(tool, move |args| {
                    let log = log.clone();
                    Box::pin(async move {
                        let limit = match args.get("limit") {
                            Some(limit) => limit.as_u64().filter(|size| (1..=500).contains(size))
                                .ok_or_else(|| McpError::InvalidInput("log entry limit must be 1 to 500".into()))? as usize,
                            None => 100,
                        };
                        tokio::task::spawn_blocking(move || {
                            let summary = log_summary(&log, limit)?;
                            if last { Ok(json!({"last_error":summary["last_error"]})) }
                            else { Ok(summary) }
                        }).await.map_err(|_| McpError::ExecutionError("log reader failed".into()))?
                    })
                }).description("Inspect bounded severity metadata in the configured application log export")
                    .number_param("limit", "Maximum recent entries to inspect", false).build());
            }
        }
        if let Some(log) = self.browser_log {
            server.tools().register(
                ToolBuilder::new("browser_logs", move |_| {
                    let log = log.clone();
                    Box::pin(async move {
                        tokio::task::spawn_blocking(move || log_summary(&log, 500))
                            .await
                            .map_err(|_| {
                                McpError::ExecutionError("browser log reader failed".into())
                            })?
                    })
                })
                .description(
                    "Count console events in a configured browser log snapshot by severity",
                )
                .build(),
            );
        }
        if let Some((pool, allowed)) = self.database {
            server.tools().register(ToolBuilder::new("database_connections", |_| {
                Box::pin(async { Ok(json!({"connections":[{"name":"diagnostics","driver":"sqlite","read_only":true}]})) })
            }).description("Show the configured diagnostics database alias and driver").build());
            let report_pool = pool.clone();
            let report_tables = allowed.clone();
            server.tools().register(
                ToolBuilder::new("database_query", move |args| {
                    let pool = report_pool.clone();
                    let allowed = report_tables.clone();
                    Box::pin(async move { database_report(&pool, &allowed, args).await })
                })
                .description("Run a predefined, bounded read-only SQLite report")
                .string_param("table", "An enabled table name", true)
                .enum_param("report", "Predefined report", vec!["row_count"], true)
                .build(),
            );
            server.tools().register(
                ToolBuilder::new("database_tables", {
                    let tables = allowed.clone();
                    move |_| {
                        let tables = tables.clone();
                        Box::pin(async move { Ok(json!({"driver":"sqlite","tables":tables})) })
                    }
                })
                .description("List explicitly enabled SQLite diagnostic tables")
                .build(),
            );
            server.tools().register(ToolBuilder::new("database_schema", move |args| {
                let pool = pool.clone();
                let allowed = allowed.clone();
                Box::pin(async move {
                    let table = args["table"].as_str().unwrap_or_default();
                    if !allowed.iter().any(|item| item == table) {
                        return Err(McpError::InvalidInput("table is outside the diagnostics allowlist".into()));
                    }
                    let columns = tokio::time::timeout(REQUEST_TIMEOUT, sqlx::query_as::<_, (String, String, bool, i64)>(
                        "SELECT name, type, \"notnull\", pk FROM pragma_table_info(?) ORDER BY cid LIMIT 256",
                    ).bind(table).fetch_all(&pool)).await
                        .map_err(|_| McpError::Timeout)?
                        .map_err(|_| McpError::ExecutionError("could not inspect SQLite schema".into()))?;
                    Ok(json!({"table":table,"columns": columns.into_iter().map(|(name, kind, not_null, primary_key)| {
                        json!({"name":name,"type":kind,"nullable":!not_null,"primary_key":primary_key > 0})
                    }).collect::<Vec<_>>() }))
                })
            }).description("Read columns of an allowlisted SQLite table")
                .string_param("table", "An enabled table name", true).build());
        }
        if let Some((client, origin)) = self.browser {
            server.tools().register(
                ToolBuilder::new("browser_status", move |_| {
                    let client = client.clone();
                    let origin = origin.clone();
                    Box::pin(async move {
                        let (version, targets) = tokio::try_join!(
                            get(&client, &origin, "/json/version"),
                            get(&client, &origin, "/json/list"),
                        )?;
                        let mut counts = std::collections::BTreeMap::<&str, usize>::new();
                        for entry in targets.as_array().ok_or_else(|| {
                            McpError::ProtocolError("invalid browser target catalog".into())
                        })? {
                            let kind = match entry["type"].as_str() {
                                Some("page") => "page",
                                Some("iframe") => "iframe",
                                Some("service_worker") => "service_worker",
                                Some("worker") => "worker",
                                _ => "other",
                            };
                            *counts.entry(kind).or_default() += 1;
                        }
                        let protocol = version["Protocol-Version"].as_str().filter(|value| {
                            value.len() < 32
                                && value
                                    .bytes()
                                    .all(|byte| byte.is_ascii_digit() || byte == b'.')
                        });
                        let browser = version["Browser"].as_str().filter(|value| {
                            value.len() < 64
                                && value.bytes().all(|byte| {
                                    byte.is_ascii_alphanumeric() || b"/.-".contains(&byte)
                                })
                        });
                        Ok(json!({"browser":browser,"protocol":protocol,"targets":counts}))
                    })
                })
                .description("Read local browser version and aggregate target counts")
                .build(),
            );
        }
    }
}

async fn database_report(pool: &SqlitePool, enabled: &[String], args: Value) -> McpResult<Value> {
    const SAMPLE_CAP: i64 = 10_000;
    let table = args["table"].as_str().unwrap_or_default();
    if args["report"] != "row_count"
        || args.as_object().is_none_or(|args| args.len() != 2)
        || !safe_identifier(table)
        || !enabled.iter().any(|name| name == table)
    {
        return Err(McpError::InvalidInput(
            "unknown SQLite diagnostics report or table".into(),
        ));
    }
    let result = tokio::time::timeout(REQUEST_TIMEOUT, async {
        let table_type: Option<String> = sqlx::query_scalar(
            "SELECT type FROM pragma_table_list WHERE schema = 'main' AND name = ? LIMIT 1",
        )
        .bind(table)
        .fetch_optional(pool)
        .await?;
        if table_type.as_deref() != Some("table") || table.starts_with("sqlite_") {
            return Ok(None);
        }
        let query = format!("SELECT count(*) FROM (SELECT 1 FROM main.\"{table}\" LIMIT ?)");
        let count = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(query))
            .bind(SAMPLE_CAP + 1)
            .fetch_one(pool)
            .await?;
        Ok::<_, sqlx::Error>(Some(count))
    })
    .await
    .map_err(|_| McpError::Timeout)?
    .map_err(|_| McpError::ExecutionError("configured SQLite report failed".into()))?;
    let count = result.ok_or_else(|| {
        McpError::InvalidInput("the report requires an ordinary allowlisted SQLite table".into())
    })?;
    Ok(
        json!({"table":table,"report":"row_count","count":count.min(SAMPLE_CAP),"capped":count > SAMPLE_CAP}),
    )
}

fn log_summary(path: &Path, limit: usize) -> McpResult<Value> {
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|_| McpError::ExecutionError("log export unavailable".into()))?;
    if !metadata.is_file() || metadata.len() > MAX_BROWSER_RESPONSE as u64 {
        return Err(McpError::InvalidInput(
            "log export exceeds size or file-type limit".into(),
        ));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .map_err(|_| McpError::ExecutionError("log export unavailable".into()))?
        .take(MAX_BROWSER_RESPONSE as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| McpError::ExecutionError("log export could not be read".into()))?;
    if bytes.len() > MAX_BROWSER_RESPONSE {
        return Err(McpError::InvalidInput(
            "log export exceeds size limit".into(),
        ));
    }
    let mut counts = std::collections::BTreeMap::<&str, usize>::new();
    let mut last_error = None;
    let mut inspected = 0;
    for line in bytes
        .rsplit(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .take(limit)
    {
        let event: Value = serde_json::from_slice(line).map_err(|_| {
            McpError::InvalidInput("log export must contain newline-delimited JSON".into())
        })?;
        let level = match event["level"].as_str() {
            Some("warning" | "warn" | "WARN") => "warning",
            Some("error" | "severe" | "ERROR") => "error",
            Some("fatal" | "critical" | "alert" | "emergency") => "critical",
            Some("info" | "log" | "INFO") => "info",
            Some("debug" | "DEBUG") => "debug",
            _ => "other",
        };
        if last_error.is_none() && matches!(level, "error" | "critical") {
            last_error = Some(json!({"level":level,"entries_since":inspected}));
        }
        inspected += 1;
        *counts.entry(level).or_default() += 1;
    }
    Ok(json!({"levels":counts,"inspected":inspected,"last_error":last_error}))
}

fn safe_identifier(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

async fn get(client: &reqwest::Client, origin: &reqwest::Url, path: &str) -> McpResult<Value> {
    let url = origin
        .join(path)
        .map_err(|_| McpError::Internal("invalid diagnostics endpoint".into()))?;
    let mut reply =
        client.get(url).send().await.map_err(|_| {
            McpError::ExecutionError("local browser diagnostics unavailable".into())
        })?;
    if !reply.status().is_success() {
        return Err(McpError::ExecutionError(
            "local browser diagnostics returned an error".into(),
        ));
    }
    let mut body = Vec::new();
    while let Some(chunk) = reply
        .chunk()
        .await
        .map_err(|_| McpError::ExecutionError("local browser diagnostics interrupted".into()))?
    {
        if chunk.len() > MAX_BROWSER_RESPONSE - body.len() {
            return Err(McpError::ProtocolError(
                "browser diagnostics response exceeds limit".into(),
            ));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(serde_json::from_slice(&body)?)
}
