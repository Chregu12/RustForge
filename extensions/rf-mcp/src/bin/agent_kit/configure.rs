use std::{env, net::SocketAddr, time::Duration};

use axum::{
    http::{header, StatusCode},
    response::IntoResponse,
    routing::get,
    Json, Router,
};
use serde_json::json;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

use super::{database_path, invalid, validate_provider_base, KitResult};

pub(super) const SLACK_ENV: [&str; 3] = [
    "RF_SLACK_TEAM",
    "RF_SLACK_SIGNING_SECRET",
    "RF_SLACK_BOT_TOKEN",
];
pub(super) const TELEGRAM_ENV: [&str; 2] = ["RF_TELEGRAM_BOT_TOKEN", "RF_TELEGRAM_WEBHOOK_TOKEN"];
pub(super) const GITHUB_ENV: [&str; 4] = [
    "RF_GITHUB_REPOSITORY",
    "RF_GITHUB_MENTION",
    "RF_GITHUB_WEBHOOK_SECRET",
    "RF_GITHUB_API_TOKEN",
];
pub(super) const TEAMS_ENV: [&str; 4] = [
    "RF_TEAMS_APP_ID",
    "RF_TEAMS_APP_SECRET",
    "RF_TEAMS_TENANT",
    "RF_TEAMS_SERVICE_URL",
];
pub(super) const CARD_ENV: [&str; 3] = [
    "RF_AGENT_CARD_TITLE",
    "RF_AGENT_CARD_BUTTON",
    "RF_AGENT_CARD_URL",
];
const WEB_ENV: [&str; 1] = ["RF_AGENT_WEB_TOKEN"];
const CONNECTIONS: [&str; 5] = ["web", "slack", "telegram", "github", "teams"];

const MCP_SOURCES: [(&str, &str, &str, &str, &str); 4] = [
    (
        "custom",
        "mcp_",
        "RF_AGENT_MCP_URL",
        "RF_AGENT_MCP_TOOLS",
        "RF_AGENT_MCP_TOKEN",
    ),
    (
        "github",
        "github_mcp_",
        "RF_AGENT_MCP_GITHUB_URL",
        "RF_AGENT_MCP_GITHUB_TOOLS",
        "RF_AGENT_MCP_GITHUB_TOKEN",
    ),
    (
        "linear",
        "linear_mcp_",
        "RF_AGENT_MCP_LINEAR_URL",
        "RF_AGENT_MCP_LINEAR_TOOLS",
        "RF_AGENT_MCP_LINEAR_TOKEN",
    ),
    (
        "playwright",
        "playwright_mcp_",
        "RF_AGENT_MCP_PLAYWRIGHT_URL",
        "RF_AGENT_MCP_PLAYWRIGHT_TOOLS",
        "RF_AGENT_MCP_PLAYWRIGHT_TOKEN",
    ),
];

pub(super) struct McpSource {
    pub name: &'static str,
    pub prefix: &'static str,
    pub url: String,
    pub tools: Vec<String>,
    pub token: Option<String>,
}

pub(super) fn mcp_sources() -> KitResult<Vec<McpSource>> {
    mcp_sources_for("RF_AGENT_MCP_READ_ONLY", "unattended read access")
}

pub(super) fn mcp_review_sources() -> KitResult<Vec<McpSource>> {
    mcp_sources_for("RF_AGENT_MCP_REVIEW", "human-approved execution")
}

fn mcp_sources_for(opt_in: &str, purpose: &str) -> KitResult<Vec<McpSource>> {
    let mut sources = Vec::new();
    for (name, prefix, url_variable, tools_variable, token_variable) in MCP_SOURCES {
        if [url_variable, tools_variable, token_variable]
            .into_iter()
            .all(|variable| env::var_os(variable).is_none())
        {
            continue;
        }
        if env::var(opt_in).as_deref() != Ok("1") {
            return Err(invalid(format!(
                "set {opt_in}=1 only for tools authorized for {purpose}"
            ))
            .into());
        }
        let url = super::required(url_variable)?;
        validate_provider_base(&url).map_err(|_| {
            invalid(format!(
                "{url_variable} must be an HTTPS or loopback HTTP endpoint"
            ))
        })?;
        let tools = super::required(tools_variable)?
            .split(',')
            .map(str::trim)
            .filter(|tool| !tool.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if tools.is_empty() {
            return Err(invalid(format!(
                "{tools_variable} must include an explicit tool allowlist"
            ))
            .into());
        }
        sources.push(McpSource {
            name,
            prefix,
            url,
            tools,
            token: env::var(token_variable).ok(),
        });
    }
    Ok(sources)
}

pub(super) fn connection_settings(name: &str) -> Option<&'static [&'static str]> {
    match name {
        "web" => Some(&WEB_ENV),
        "slack" => Some(&SLACK_ENV),
        "telegram" => Some(&TELEGRAM_ENV),
        "github" => Some(&GITHUB_ENV),
        "teams" => Some(&TEAMS_ENV),
        _ => None,
    }
}

fn present(name: &str) -> bool {
    env::var(name).is_ok_and(|value| !value.trim().is_empty())
}

/// Validate local startup conditions without initializing a provider or sending requests.
pub(super) fn doctor() -> KitResult<()> {
    let mut issues = Vec::new();
    let provider = env::var("RF_AGENT_PROVIDER").unwrap_or_else(|_| "local".into());
    let provider_key = match provider.as_str() {
        "local" | "compatible" => None,
        "openai" => Some("OPENAI_API_KEY"),
        "anthropic" => Some("ANTHROPIC_API_KEY"),
        "gemini" => Some("GEMINI_API_KEY"),
        _ => {
            issues.push("RF_AGENT_PROVIDER is invalid");
            None
        }
    };
    if let Some(key) = provider_key {
        if !present(key) {
            issues.push(key);
        }
    }
    if provider == "compatible" && !present("RF_AGENT_BASE_URL")
        || env::var("RF_AGENT_BASE_URL").is_ok_and(|url| validate_provider_base(&url).is_err())
    {
        issues.push("RF_AGENT_BASE_URL");
    }
    if env::var("RF_AGENT_LISTEN").is_ok_and(|value| value.parse::<SocketAddr>().is_err()) {
        issues.push("RF_AGENT_LISTEN");
    }
    let review_mode = env::var("RF_AGENT_MCP_REVIEW").as_deref() == Ok("1");
    let sources = if review_mode {
        mcp_review_sources()
    } else {
        mcp_sources()
    };
    let mcp = match sources {
        Ok(sources) => {
            if review_mode && !sources.is_empty() && !present("RF_AGENT_MCP_REVIEW_VERSION") {
                issues.push("RF_AGENT_MCP_REVIEW_VERSION");
            }
            sources
                .into_iter()
                .map(|source| source.name)
                .collect::<Vec<_>>()
        }
        Err(_) => {
            issues.push("check MCP URLs, explicit tool lists and execution opt-in");
            Vec::new()
        }
    };
    if CARD_ENV.iter().any(|key| env::var_os(key).is_some()) {
        issues.extend(CARD_ENV.into_iter().filter(|key| !present(key)));
    }
    let path = database_path();
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(std::path::Path::new("."));
    if !parent.is_dir() || path.exists() && !path.is_file() {
        issues.push("RF_AGENT_DATABASE");
    }
    let mut configured = Vec::new();
    for name in CONNECTIONS {
        let required = connection_settings(name).expect("known connection");
        if required.iter().all(|key| env::var_os(key).is_none()) {
            continue;
        }
        if name == "web"
            && env::var("RF_AGENT_WEB_TOKEN").is_ok_and(|token| {
                rf_ai::converse::WebChat::bearer_token(
                    token,
                    rf_ai::converse::Principal::new("setup-check", "operator"),
                )
                .is_err()
            })
        {
            issues.push("RF_AGENT_WEB_TOKEN");
            continue;
        }
        let missing = required
            .iter()
            .copied()
            .filter(|key| !present(key))
            .collect::<Vec<_>>();
        if missing.is_empty() {
            configured.push(name);
        } else {
            issues.extend(missing);
        }
    }
    if configured.is_empty() {
        issues.push("configure at least one connection");
    }
    println!(
        "{}",
        json!({
            "status": if issues.is_empty() { "ready" } else { "needs_configuration" },
            "connections": configured,
            "mcp_clients": mcp,
            "issues": issues,
        })
    );
    if issues.is_empty() {
        Ok(())
    } else {
        Err(invalid("Agent Kit configuration check failed").into())
    }
}

pub(super) fn read_only_pool() -> sqlx::SqlitePool {
    SqlitePoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(1))
        .connect_lazy_with(
            SqliteConnectOptions::new()
                .filename(database_path())
                .read_only(true)
                .busy_timeout(Duration::from_millis(300)),
        )
}

pub(super) fn health_router(live: bool) -> Router {
    let pool = read_only_pool();
    Router::new()
        .route("/health", get(|| async { "ready" }))
        .route(
            "/ready",
            get(move || {
                let pool = pool.clone();
                async move {
                    let ready = tokio::time::timeout(Duration::from_secs(1), async {
                        let ready = sqlx::query_scalar::<_, i64>(
                        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='rf_ai_threads')
                         AND (? OR EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='rf_converse_jobs'))",
                    ).bind(live).fetch_one(&pool).await?;
                    Ok::<_, sqlx::Error>(ready != 0)
                })
                    .await
                    .is_ok_and(|result| result.unwrap_or(false));
                    let status = if ready {
                        StatusCode::OK
                    } else {
                        StatusCode::SERVICE_UNAVAILABLE
                    };
                    (
                        status,
                        [(header::CACHE_CONTROL, "no-store")],
                        Json(json!({"status":if ready {"ready"} else {"unavailable"}})),
                    )
                        .into_response()
                }
            }),
        )
}
