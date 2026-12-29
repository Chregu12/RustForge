use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

use axum::{
    extract::Json,
    http::{header, StatusCode},
    response::IntoResponse,
    routing::post,
    Router,
};
use rf_mcp::{
    HttpOptions, McpAccess, McpClient, McpConfig, McpServer, PromptBuilder, ResourceBuilder,
    ResourceContent, ToolBuilder,
};
use serde_json::{json, Value};
use tokio::net::TcpListener;

const ACCEPT: &str = "application/json, text/event-stream";

#[tokio::test]
async fn isolated_http_mcp_serves_tools_prompts_resources_and_rejects_invalid_origins() {
    let calls = Arc::new(AtomicUsize::new(0));
    let tracked = calls.clone();
    let server = McpServer::isolated(McpConfig::new("fixture"));
    server.tools().register(
        ToolBuilder::new("weather", move |input| {
            let tracked = tracked.clone();
            Box::pin(async move {
                tracked.fetch_add(1, Ordering::SeqCst);
                Ok(json!({"city": input["city"], "temperature": 19}))
            })
        })
        .string_param("city", "City to look up", true)
        .build(),
    );
    server
        .prompts()
        .register(PromptBuilder::new("summary", "Summarize {{language}} {{topic}}").build());
    server.resources().register(
        ResourceBuilder::new("fixture://docs/getting-started")
            .handler(|uri| async { Ok(ResourceContent::markdown(uri, "# Start here")) })
            .build()
            .unwrap(),
    );
    server.resources().register(
        ResourceBuilder::new("fixture://books/{book}")
            .handler(|uri| async { Ok(ResourceContent::text(uri, "Book")) })
            .build()
            .unwrap(),
    );

    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let base = format!("http://{address}/mcp");
    let options = HttpOptions::new(&address.to_string())
        .unwrap()
        .allow_origin("https://app.example.test")
        .unwrap();
    let router = server.http_router(options);
    let serve = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let mcp = McpClient::connect(&base, None).await.unwrap();
    let tools = mcp.list_tools().await.unwrap();
    assert_eq!(tools[0].name, "weather");
    assert_eq!(tools[0].input_schema["required"][0], "city");
    let forecast = mcp
        .call_tool("weather", json!({"city":"Bern"}))
        .await
        .unwrap();
    assert!(!forecast.is_error);
    assert_eq!(forecast.structured_content.unwrap()["temperature"], 19);
    let invalid = mcp.call_tool("weather", json!({"city":7})).await.unwrap();
    assert!(invalid.is_error);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let client = reqwest::Client::new();
    let raw = |id: Option<u64>, method: &str, params: Value| {
        let mut body = json!({"jsonrpc":"2.0","method":method,"params":params});
        if let Some(id) = id {
            body["id"] = json!(id);
        }
        client
            .post(&base)
            .header(header::ACCEPT, ACCEPT)
            .json(&body)
    };
    let test = raw(
        None,
        "tools/call",
        json!({"name":"weather","arguments":{"city":"Bern"}}),
    )
    .send()
    .await
    .unwrap();
    assert_eq!(test.status(), StatusCode::ACCEPTED);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let bad_origin = raw(Some(1), "ping", json!({}))
        .header(header::ORIGIN, "https://attacker.example.test")
        .send()
        .await
        .unwrap();
    assert_eq!(bad_origin.status(), StatusCode::FORBIDDEN);
    let bad_host = raw(Some(1), "ping", json!({}))
        .header(header::HOST, "foreign.example.test")
        .send()
        .await
        .unwrap();
    assert_eq!(bad_host.status(), StatusCode::FORBIDDEN);
    let wrong_version = raw(Some(1), "ping", json!({}))
        .header("mcp-protocol-version", "2000-01-01")
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_version.status(), StatusCode::BAD_REQUEST);
    let configured_origin = raw(Some(1), "ping", json!({}))
        .header(header::ORIGIN, "https://app.example.test")
        .send()
        .await
        .unwrap();
    assert_eq!(configured_origin.status(), StatusCode::OK);
    assert_eq!(
        client.get(&base).send().await.unwrap().status(),
        StatusCode::METHOD_NOT_ALLOWED
    );

    let list: Value = raw(Some(2), "resources/list", json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list["result"]["resources"].as_array().unwrap().len(), 1);
    let templates: Value = raw(Some(3), "resources/templates/list", json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        templates["result"]["resourceTemplates"][0]["uriTemplate"],
        "fixture://books/{book}"
    );
    let book: Value = raw(
        Some(4),
        "resources/read",
        json!({"uri":"fixture://books/mcp"}),
    )
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    assert_eq!(book["result"]["contents"][0]["text"], "Book");
    let not_a_book: Value = raw(
        Some(5),
        "resources/read",
        json!({"uri":"fixture://other/mcp"}),
    )
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    assert_eq!(not_a_book["error"]["code"], -32002);
    let prompt: Value = raw(
        Some(6),
        "prompts/get",
        json!({"name":"summary","arguments":{
            "topic":"{{language}}","language":"English"
        }}),
    )
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    assert_eq!(
        prompt["result"]["messages"][0]["content"]["text"],
        "Summarize English {{language}}"
    );
    mcp.close().await.unwrap();
    serve.abort();
}

#[tokio::test]
async fn remote_client_negotiates_version_keeps_session_and_reads_sse_responses() {
    async fn handler(
        headers: axum::http::HeaderMap,
        Json(request): Json<Value>,
    ) -> axum::response::Response {
        assert_eq!(headers[header::AUTHORIZATION], "Bearer fixture-only");
        match request["method"].as_str().unwrap() {
            "initialize" => (
                [("mcp-session-id", "test-session")],
                Json(json!({"jsonrpc":"2.0","id":request["id"],"result":{
                    "protocolVersion":"2025-03-26","serverInfo":{"name":"fixture","version":"1"},"capabilities":{"tools":{}}
                }})),
            ).into_response(),
            method => {
                assert_eq!(headers["mcp-session-id"], "test-session");
                assert_eq!(headers["mcp-protocol-version"], "2025-03-26");
                if method == "notifications/initialized" {
                    return StatusCode::ACCEPTED.into_response();
                }
                let result = if request["params"]["cursor"] == "next-page" {
                    json!({"tools":[{"name":"second","inputSchema":{"type":"object"}}]})
                } else {
                    json!({"tools":[{"name":"first","inputSchema":{"type":"object"}}], "nextCursor":"next-page"})
                };
                let value = json!({"jsonrpc":"2.0","id":request["id"],"result":result});
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    format!(": heartbeat\r\n\r\nevent: message\r\ndata: {value}\r\n\r\n"),
                ).into_response()
            }
        }
    }
    let app = Router::new().route("/mcp", post(handler));
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let base = format!("http://{}/mcp", listener.local_addr().unwrap());
    let serve = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = McpClient::connect(&base, Some("fixture-only"))
        .await
        .unwrap();
    let tools = client.list_tools().await.unwrap();
    assert_eq!(
        tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        ["first", "second"]
    );
    client.close().await.unwrap();
    serve.abort();
}

#[cfg(feature = "agent")]
#[tokio::test]
async fn agent_calls_only_the_discovered_allowlist() {
    use rf_ai::{
        mock::text_response, Agent, ChatResponse, ContentBlock, MockChatProvider, Role, Usage,
    };
    let server = McpServer::isolated(McpConfig::new("tools"));
    server.tools().register(
        ToolBuilder::new("lookup", |_| Box::pin(async { Ok(json!({"value":42})) })).build(),
    );
    server.tools().register(
        ToolBuilder::new("hidden", |_| {
            Box::pin(async { panic!("allowlist violated") })
        })
        .build(),
    );
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = server.http_router(HttpOptions::new(&address.to_string()).unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let client = McpClient::connect(&format!("http://{address}/mcp"), None)
        .await
        .unwrap();
    let tool = ChatResponse {
        id: "tool-use".into(),
        model: "fixture".into(),
        role: Role::Assistant,
        stop_reason: Some("tool_use".into()),
        content: vec![ContentBlock::ToolUse {
            id: "call-1".into(),
            name: "mcp_lookup".into(),
            input: json!({}),
        }],
        usage: Usage::default(),
    };
    let model = MockChatProvider::new(vec![tool, text_response("Confirmed 42")]);
    let agent = rf_mcp::agent::AgentTools::discover(client, "mcp_", &["lookup"])
        .await
        .unwrap()
        .attach(Agent::new(model));
    assert_eq!(
        agent.run("What is the value?").await.unwrap(),
        "Confirmed 42"
    );
    task.abort();
}

#[tokio::test]
async fn real_mcp_client_can_negotiate_sse_for_tools_and_notifications() {
    let server = McpServer::isolated(McpConfig::new("event-fixture"));
    server.tools().register(
        ToolBuilder::new("status", |_| Box::pin(async { Ok(json!({"ready":true})) })).build(),
    );
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let url = format!("http://{address}/mcp");
    let router = server.http_router(
        HttpOptions::new(&address.to_string())
            .unwrap()
            .prefer_events(true),
    );
    let serving = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let client = McpClient::connect(&url, None).await.unwrap();
    let outcome = client.call_tool("status", json!({})).await.unwrap();
    assert_eq!(outcome.structured_content.unwrap()["ready"], true);
    let raw = reqwest::Client::new();
    let ping = json!({"jsonrpc":"2.0","id":"ping-1","method":"ping"});
    let response = raw
        .post(&url)
        .header(header::ACCEPT, "text/event-stream")
        .json(&ping)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "text/event-stream"
    );
    assert!(response.text().await.unwrap().contains("\"id\":\"ping-1\""));
    let response = raw
        .post(&url)
        .header(header::ACCEPT, "text/event-stream;q=0")
        .json(&ping)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_ACCEPTABLE);
    let response = raw
        .post(&url)
        .header(header::ACCEPT, "text/event-stream")
        .json(&json!({"jsonrpc":"2.0", "method":"notifications/initialized"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert!(response.bytes().await.unwrap().is_empty());
    serving.abort();
}

#[tokio::test]
async fn authenticated_sessions_resume_one_dropped_stream_without_reexecuting_tools() {
    use tokio::{
        sync::Notify,
        time::{timeout, Duration},
    };
    let calls = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(Notify::new());
    let server = McpServer::isolated(McpConfig::new("resumption-fixture"));
    let (tracked, wait) = (calls.clone(), release.clone());
    server.tools().register(
        ToolBuilder::new("slow", move |_| {
            let (tracked, wait) = (tracked.clone(), wait.clone());
            Box::pin(async move {
                tracked.fetch_add(1, Ordering::SeqCst);
                wait.notified().await;
                Ok(json!({"result":"complete"}))
            })
        })
        .build(),
    );
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let options = HttpOptions::new(&address.to_string())
        .unwrap()
        .resumable_sessions(
            |headers| match headers.get(header::AUTHORIZATION)?.to_str().ok()? {
                "Bearer alice" => Some("alice".into()),
                "Bearer bob" => Some("bob".into()),
                _ => None,
            },
        );
    let router = server.http_router(options);
    let serving = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let client = reqwest::Client::new();
    let url = format!("http://{address}/mcp");
    let init = client.post(&url).bearer_auth("alice").header(header::ACCEPT,ACCEPT).json(&json!({
        "jsonrpc":"2.0","method":"initialize","id":"init","params":{"protocolVersion":"2025-11-25"}
    })).send().await.unwrap().error_for_status().unwrap();
    let session = init.headers()["mcp-session-id"].clone();
    let send = |method: reqwest::Method, identity: &str| {
        client
            .request(method, &url)
            .bearer_auth(identity)
            .header(header::ACCEPT, ACCEPT)
            .header("mcp-session-id", session.clone())
            .header("mcp-protocol-version", "2025-11-25")
    };
    let body = json!({"jsonrpc":"2.0","method":"tools/call","id":"one","params":{"name":"slow","arguments":{}}});
    let mut call = send(reqwest::Method::POST, "alice")
        .json(&body)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let mut priming = String::new();
    timeout(Duration::from_secs(5), async {
        while !priming.contains("\n\n") {
            priming.push_str(std::str::from_utf8(&call.chunk().await.unwrap().unwrap()).unwrap());
        }
    })
    .await
    .unwrap();
    let cursor = priming
        .lines()
        .find_map(|line| line.strip_prefix("id: "))
        .unwrap();
    drop(call);
    assert_eq!(
        send(reqwest::Method::GET, "bob")
            .header("last-event-id", cursor)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(reqwest::Method::POST, "alice")
            .json(&body)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    let resumed = send(reqwest::Method::GET, "alice")
        .header("last-event-id", cursor)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    release.notify_one();
    let response = timeout(Duration::from_secs(5), resumed.text())
        .await
        .unwrap()
        .unwrap();
    assert!(response.contains("\"id\":\"one\""));
    assert!(response.contains("complete"));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        send(reqwest::Method::DELETE, "alice")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        send(reqwest::Method::GET, "alice")
            .header("last-event-id", cursor)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    serving.abort();
}

#[tokio::test]
async fn mcp_client_resumes_after_proxy_disconnect_without_retrying_the_post() {
    use axum::{
        body::Body,
        extract::Request,
        middleware::{from_fn, Next},
    };
    use futures::StreamExt;

    let calls = Arc::new(AtomicUsize::new(0));
    let ready = Arc::new(tokio::sync::Notify::new());
    let server = McpServer::isolated(McpConfig::new("resume-client"));
    let (tracked, wait) = (calls.clone(), ready.clone());
    server.tools().register(
        ToolBuilder::new("slow", move |_| {
            let (tracked, wait) = (tracked.clone(), wait.clone());
            Box::pin(async move {
                tracked.fetch_add(1, Ordering::SeqCst);
                wait.notified().await;
                Ok(json!({"result":"done"}))
            })
        })
        .build(),
    );
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = server
        .http_router(
            HttpOptions::new(&address.to_string())
                .unwrap()
                .resumable_sessions(|headers| {
                    (headers.get(header::AUTHORIZATION)?.to_str().ok()? == "Bearer fixture")
                        .then(|| "fixture".into())
                }),
        )
        .layer(from_fn(move |request: Request, next: Next| {
            let ready = ready.clone();
            async move {
                let method = request.method().clone();
                if method == reqwest::Method::GET {
                    ready.notify_one();
                }
                let response = next.run(request).await;
                if method == reqwest::Method::POST
                    && response
                        .headers()
                        .get(header::CONTENT_TYPE)
                        .is_some_and(|value| value == "text/event-stream")
                {
                    let (parts, body) = response.into_parts();
                    return axum::response::Response::from_parts(
                        parts,
                        Body::from_stream(body.into_data_stream().take(1)),
                    );
                }
                response
            }
        }));
    let serving = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let client = McpClient::connect(&format!("http://{address}/mcp"), Some("fixture"))
        .await
        .unwrap();
    let answer = tokio::time::timeout(
        std::time::Duration::from_secs(8),
        client.call_tool("slow", json!({})),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(answer.structured_content.unwrap()["result"], "done");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    client.close().await.unwrap();
    serving.abort();
}

#[tokio::test]
async fn http_grants_filter_catalog_and_enforce_tool_prompt_and_resource_access() {
    let server = McpServer::isolated(McpConfig::new("authorized-fixture"));
    server.tools().register(
        ToolBuilder::new("identity", |_| {
            Box::pin(async { Ok(json!({"principal":rf_mcp::current_principal()})) })
        })
        .build(),
    );
    server.tools().register(
        ToolBuilder::new("hidden", |_| {
            Box::pin(async { panic!("unauthorized tool invoked") })
        })
        .build(),
    );
    server.resources().register(
        ResourceBuilder::new("fixture://public/{name}")
            .handler(|uri| async { Ok(ResourceContent::markdown(uri, "allowed data")) })
            .build()
            .unwrap(),
    );
    server.resources().register(
        ResourceBuilder::new("fixture://private")
            .handler(|_| async { panic!("unauthorized resource fetched") })
            .build()
            .unwrap(),
    );
    server
        .prompts()
        .register(PromptBuilder::new("public", "hello").build());
    server
        .prompts()
        .register(PromptBuilder::new("private", "restricted").build());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let url = format!("http://{address}/mcp");
    let router = server.http_router(HttpOptions::new(&address.to_string()).unwrap().authorized(
        |headers| {
            (headers.get(header::AUTHORIZATION)?.to_str().ok()? == "Bearer reader").then(|| {
                McpAccess::new("tenant-a:reader")
                    .allow_tool("identity")
                    .allow_resource("fixture://public/{name}")
                    .allow_prompt("public")
            })
        },
    ));
    let serving = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let raw = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(3))
        .build()
        .unwrap();
    assert_eq!(
        raw.post(&url)
            .json(&json!({"jsonrpc":"2.0","id":"before","method":"ping"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );

    let client = McpClient::connect(&url, Some("reader")).await.unwrap();
    assert_eq!(
        client
            .list_tools()
            .await
            .unwrap()
            .into_iter()
            .map(|t| t.name)
            .collect::<Vec<_>>(),
        ["identity"]
    );
    let identity = client
        .call_tool("identity", json!({}))
        .await
        .unwrap()
        .structured_content
        .unwrap();
    assert_eq!(identity["principal"], "tenant-a:reader");
    assert!(client.call_tool("hidden", json!({})).await.is_err());

    let rpc = |method: &'static str, params: Value| {
        raw.post(&url)
            .bearer_auth("reader")
            .header(header::ACCEPT, ACCEPT)
            .json(&json!({"jsonrpc":"2.0","id":"query","method":method,"params":params}))
    };
    let templates: Value = rpc("resources/templates/list", json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        templates["result"]["resourceTemplates"][0]["uriTemplate"],
        "fixture://public/{name}"
    );
    let resources: Value = rpc("resources/list", json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(resources["result"]["resources"], json!([]));
    let public: Value = rpc("resources/read", json!({"uri":"fixture://public/example"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(public["result"]["contents"][0]["text"], "allowed data");
    let private: Value = rpc("resources/read", json!({"uri":"fixture://private"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(private["error"]["code"], -32002);

    let prompts: Value = rpc("prompts/list", json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(prompts["result"]["prompts"].as_array().unwrap().len(), 1);
    assert_eq!(prompts["result"]["prompts"][0]["name"], "public");
    let private: Value = rpc("prompts/get", json!({"name":"private"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(private["error"]["code"], -32001);
    serving.abort();
}

#[tokio::test]
async fn changing_server_grants_invalidates_existing_resumable_replies() {
    let grant = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let server = McpServer::isolated(McpConfig::new("revoked-grant-fixture"));
    server.tools().register(
        ToolBuilder::new("reason", |_| {
            Box::pin(async { Ok(json!({"result":"previously permitted"})) })
        })
        .build(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let url = format!("http://{address}/mcp");
    let router = server.http_router(
        HttpOptions::new(&address.to_string())
            .unwrap()
            .resumable_sessions(|headers| {
                (headers.get(header::AUTHORIZATION)?.to_str().ok()? == "Bearer owner")
                    .then(|| "owner".into())
            })
            .authorized({
                let grant = grant.clone();
                move |headers| {
                    if headers.get(header::AUTHORIZATION)?.to_str().ok()? != "Bearer owner" {
                        return None;
                    }
                    let access = McpAccess::new("tenant-a:owner");
                    Some(if grant.load(Ordering::Acquire) {
                        access.allow_tool("reason")
                    } else {
                        access
                    })
                }
            }),
    );
    let serving = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(3))
        .build()
        .unwrap();
    let init = client.post(&url).bearer_auth("owner").header(header::ACCEPT, ACCEPT)
        .json(&json!({"jsonrpc":"2.0","id":"init","method":"initialize","params":{"protocolVersion":"2025-11-25"}}))
        .send().await.unwrap().error_for_status().unwrap();
    let session = init.headers()["mcp-session-id"].clone();
    let tool = client
        .post(&url)
        .bearer_auth("owner")
        .header(header::ACCEPT, ACCEPT)
        .header("mcp-session-id", session.clone())
        .json(
            &json!({"jsonrpc":"2.0","id":"read","method":"tools/call","params":{"name":"reason"}}),
        )
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    let cursor = tool
        .lines()
        .find_map(|line| line.strip_prefix("id: "))
        .unwrap();
    let resume = || {
        client
            .get(&url)
            .bearer_auth("owner")
            .header(header::ACCEPT, "text/event-stream")
            .header("mcp-session-id", session.clone())
            .header("last-event-id", cursor)
    };
    assert!(resume()
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap()
        .contains("previously permitted"));
    grant.store(false, Ordering::Release);
    assert_eq!(
        resume().send().await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    serving.abort();
}

#[cfg(feature = "diagnostics")]
#[tokio::test]
async fn durable_mcp_child_fixture() {
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    let Some(file) = std::env::var_os("RF_MCP_DURABLE_FIXTURE") else {
        return;
    };
    let ready = std::path::PathBuf::from(std::env::var_os("RF_MCP_DURABLE_READY").unwrap());
    let executions = std::path::Path::new(&file).with_extension("calls");
    let pool = SqlitePoolOptions::new()
        .connect_with(
            SqliteConnectOptions::new()
                .filename(file)
                .create_if_missing(true)
                .busy_timeout(std::time::Duration::from_secs(5)),
        )
        .await
        .unwrap();
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let options = HttpOptions::new(&addr.to_string())
        .unwrap()
        .durable_sessions(pool, |headers| {
            match headers.get(header::AUTHORIZATION)?.to_str().ok()? {
                "Bearer owner" => Some("owner".into()),
                "Bearer other" => Some("other".into()),
                _ => None,
            }
        })
        .await
        .unwrap()
        .authorized(
            |headers| match headers.get(header::AUTHORIZATION)?.to_str().ok()? {
                "Bearer owner" => Some(McpAccess::new("fixture:owner").allow_tool("check")),
                "Bearer other" => Some(McpAccess::new("fixture:other")),
                _ => None,
            },
        );
    let server = McpServer::isolated(McpConfig::new("restart"));
    server.tools().register(
        ToolBuilder::new("check", move |_| {
            let executions = executions.clone();
            Box::pin(async move {
                use tokio::io::AsyncWriteExt;
                let mut log = tokio::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(executions)
                    .await
                    .expect("open fixture tool invocation log");
                log.write_all(b"check\n")
                    .await
                    .expect("record tool invocation");
                log.sync_data().await.expect("persist tool invocation");
                Ok(json!({"verified":true}))
            })
        })
        .build(),
    );
    let router = server.http_router(options);
    let staged = ready.with_extension("partial");
    std::fs::write(&staged, addr.to_string()).unwrap();
    std::fs::rename(staged, ready).unwrap();
    axum::serve(listener, router).await.unwrap();
}

#[cfg(feature = "diagnostics")]
#[tokio::test]
async fn durable_mcp_replays_a_completed_tool_response_after_process_restart() {
    use std::{fs, io::ErrorKind, net::SocketAddr, time::Duration};
    use tokio::time::{sleep, Instant};

    let folder = std::env::temp_dir().join(format!("rf-mcp-replay-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&folder).unwrap();
    let spawn = |phase: &'static str| {
        let folder = &folder;
        async move {
            let ready = folder.join(format!("{phase}.ready"));
            let output = folder.join(format!("{phase}.log"));
            let log = fs::File::create(&output).unwrap();
            let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "durable_mcp_child_fixture",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env("RF_MCP_DURABLE_FIXTURE", folder.join("store.sqlite"))
                .env("RF_MCP_DURABLE_READY", &ready)
                .stdout(log.try_clone().unwrap())
                .stderr(log)
                .kill_on_drop(true)
                .spawn()
                .expect("launch durable MCP fixture");
            let deadline = Instant::now() + Duration::from_secs(10);
            let address = loop {
                if let Some(status) = child.try_wait().expect("poll durable MCP fixture") {
                    panic!(
                        "MCP fixture {phase} exited during startup ({status}): {}",
                        fs::read_to_string(&output).unwrap_or_default()
                    );
                }
                match fs::read_to_string(&ready) {
                    Ok(address) => break address.parse::<SocketAddr>().expect("fixture address"),
                    Err(error) if error.kind() == ErrorKind::NotFound => {}
                    Err(error) => panic!("read MCP fixture {phase} readiness: {error}"),
                }
                assert!(
                    Instant::now() < deadline,
                    "MCP fixture {phase} startup timed out: {}",
                    fs::read_to_string(&output).unwrap_or_default()
                );
                sleep(Duration::from_millis(20)).await;
            };
            assert!(address.ip().is_loopback());
            (child, format!("http://{address}/mcp"))
        }
    };

    let (mut process, url) = spawn("initial").await;
    let client = rf_tls::http_client_builder()
        .unwrap()
        .no_proxy()
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let init = client
        .post(&url)
        .bearer_auth("owner")
        .header(header::ACCEPT, ACCEPT)
        .json(&json!({
            "jsonrpc": "2.0",
            "method": "initialize",
            "id": "init",
            "params": { "protocolVersion": "2025-11-25" }
        }))
        .send()
        .await
        .expect("initialize first durable MCP process")
        .error_for_status()
        .unwrap();
    let session = init.headers()["mcp-session-id"].clone();
    let result = client
        .post(&url)
        .bearer_auth("owner")
        .header(header::ACCEPT, ACCEPT)
        .header("mcp-session-id", session.clone())
        .json(&json!({
            "jsonrpc": "2.0",
            "method": "tools/call",
            "id": "tool",
            "params": { "name": "check", "arguments": {} }
        }))
        .send()
        .await
        .expect("call tool in first durable MCP process")
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(result.contains("verified"));
    let cursor = result
        .lines()
        .find_map(|line| line.strip_prefix("id: "))
        .unwrap();
    process.kill().await.unwrap();
    let (mut restarted, url) = spawn("restart").await;
    let resume = |name: &str| {
        client
            .get(&url)
            .bearer_auth(name)
            .header(header::ACCEPT, "text/event-stream")
            .header("mcp-session-id", session.clone())
            .header("last-event-id", cursor)
    };
    assert_eq!(
        resume("other").send().await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    let replay = resume("owner")
        .send()
        .await
        .expect("resume durable MCP session after restarting the process")
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(replay.contains("\"verified\":true"));
    assert!(replay.contains("\"id\":\"tool\""));
    restarted.kill().await.unwrap();
    assert_eq!(
        fs::read_to_string(folder.join("store.calls")).unwrap(),
        "check\n",
        "replay must not execute the tool again"
    );
    fs::remove_dir_all(folder).unwrap();
}
