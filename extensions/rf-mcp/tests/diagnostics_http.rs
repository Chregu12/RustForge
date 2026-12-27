#![cfg(feature = "diagnostics")]

use axum::{routing::get, Json, Router};
use rf_mcp::{diagnostics::Diagnostics, HttpOptions, McpClient, McpConfig, McpServer};
use serde_json::json;
use sqlx::{sqlite::SqliteConnectOptions, SqlitePool};

#[tokio::test]
async fn opt_in_diagnostics_are_read_only_and_redact_browser_and_database_data() {
    let directory =
        std::env::temp_dir().join(format!("rf-mcp-diagnostics-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&directory).unwrap();
    let database = directory.join("fixture.sqlite");
    let connection = SqlitePool::connect_with(
        SqliteConnectOptions::new()
            .filename(&database)
            .create_if_missing(true),
    )
    .await
    .unwrap();
    sqlx::query("CREATE TABLE projects (id INTEGER PRIMARY KEY, name TEXT NOT NULL)")
        .execute(&connection)
        .await
        .unwrap();
    sqlx::query("INSERT INTO projects (name) VALUES (?)")
        .bind("fixture-confidential-row")
        .execute(&connection)
        .await
        .unwrap();
    sqlx::query("CREATE TABLE tokens (id INTEGER)")
        .execute(&connection)
        .await
        .unwrap();
    sqlx::query("CREATE VIEW project_view AS SELECT name FROM projects")
        .execute(&connection)
        .await
        .unwrap();
    sqlx::query(
        "WITH RECURSIVE fixture(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM fixture WHERE n<10000)
         INSERT INTO projects(name) SELECT 'private-fixture' FROM fixture",
    )
    .execute(&connection)
    .await
    .unwrap();
    connection.close().await;

    let chrome = Router::new()
        .route("/json/version", get(|| async { Json(json!({
            "Browser":"Chrome/149.0.1","Protocol-Version":"1.3",
            "webSocketDebuggerUrl":"ws://literal-fixture-secret"
        })) }))
        .route("/json/list", get(|| async {Json(json!([
            {"type":"page","url":"https://example.test/personal-fixture?token=test","title":"personal-fixture"},
            {"type":"service_worker","id":"test-worker"}
        ]))}));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let chrome_url = format!("http://{}", listener.local_addr().unwrap());
    let chrome_task = tokio::spawn(async move { axum::serve(listener, chrome).await.unwrap() });

    let server = McpServer::isolated(McpConfig::new("diagnostics-fixture"));
    assert!(server.tools().list().is_empty());
    assert!(Diagnostics::default()
        .browser("http://example.test:9222")
        .is_err());
    let log = directory.join("console.jsonl");
    std::fs::write(
        &log,
        format!(
            "{}\n{}\n",
            json!({"level":"error","message":"fixture-private-log"}),
            json!({"level":"info"})
        ),
    )
    .unwrap();
    Diagnostics::default()
        .sqlite(&database, &["projects", "project_view"])
        .await
        .unwrap()
        .browser(&chrome_url)
        .unwrap()
        .browser_log(&log)
        .unwrap()
        .application_log(&log)
        .unwrap()
        .register(&server);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = server.http_router(HttpOptions::new(&address.to_string()).unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = McpClient::connect(&format!("http://{address}/mcp"), None)
        .await
        .unwrap();
    let catalog = client
        .list_tools()
        .await
        .unwrap()
        .into_iter()
        .map(|tool| tool.name)
        .collect::<Vec<_>>();
    assert!(catalog.contains(&"database_query".into()));
    assert!(catalog.contains(&"database_connections".into()));
    assert!(catalog.contains(&"read_log_entries".into()));
    let logs = client
        .call_tool("browser_logs", json!({}))
        .await
        .unwrap()
        .structured_content
        .unwrap();
    assert_eq!(logs["levels"]["error"], 1);
    assert!(!logs.to_string().contains("fixture-private-log"));
    let schema = client
        .call_tool("database_schema", json!({"table":"projects"}))
        .await
        .unwrap()
        .structured_content
        .unwrap();
    assert_eq!(schema["columns"][1]["nullable"], false);
    assert!(!schema.to_string().contains("fixture-confidential-row"));
    assert!(
        client
            .call_tool("database_schema", json!({"table":"tokens"}))
            .await
            .unwrap()
            .is_error
    );
    let report = client
        .call_tool(
            "database_query",
            json!({"table":"projects","report":"row_count"}),
        )
        .await
        .unwrap()
        .structured_content
        .unwrap();
    assert_eq!(report["count"], 10000);
    assert_eq!(report["capped"], true);
    assert!(!report.to_string().contains("private-fixture"));
    for request in [
        json!({"table":"tokens","report":"row_count"}),
        json!({"table":"project_view","report":"row_count"}),
        json!({"table":"projects","report":"row_count","sql":"SELECT 1"}),
    ] {
        assert!(
            client
                .call_tool("database_query", request)
                .await
                .unwrap()
                .is_error
        );
    }
    let last = client
        .call_tool("last_error", json!({"limit":2}))
        .await
        .unwrap()
        .structured_content
        .unwrap();
    assert_eq!(last["last_error"]["level"], "error");
    assert_eq!(last["last_error"]["entries_since"], 1);
    assert!(!last.to_string().contains("private-log"));
    let recent = client
        .call_tool("read_log_entries", json!({"limit":1}))
        .await
        .unwrap()
        .structured_content
        .unwrap();
    assert_eq!(recent["inspected"], 1);
    assert!(recent["last_error"].is_null());
    let browser = client
        .call_tool("browser_status", json!({}))
        .await
        .unwrap()
        .structured_content
        .unwrap();
    assert_eq!(browser["targets"]["page"], 1);
    assert!(!browser.to_string().contains("personal-fixture"));
    assert!(!browser.to_string().contains("literal-fixture-secret"));
    task.abort();
    chrome_task.abort();
    let _ = std::fs::remove_dir_all(directory);
}

#[tokio::test]
#[ignore = "requires RF_MCP_TEST_CHROME_ORIGIN pointing to an isolated loopback Chrome DevTools instance"]
async fn local_chrome_endpoint_produces_redacted_browser_diagnostics() {
    let chrome = std::env::var("RF_MCP_TEST_CHROME_ORIGIN").unwrap();
    let server = McpServer::isolated(McpConfig::new("chrome-proof"));
    Diagnostics::default()
        .browser(&chrome)
        .unwrap()
        .register(&server);
    let response = server
        .tools()
        .execute("browser_status", json!({}))
        .await
        .unwrap();
    assert!(response["browser"]
        .as_str()
        .is_some_and(|value| value.contains("Chrome")));
    assert!(response["targets"]["page"]
        .as_u64()
        .is_some_and(|value| value > 0));
    assert!(!response.to_string().contains("webSocket"));
}
