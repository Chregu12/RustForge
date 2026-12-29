use std::{path::PathBuf, process::Stdio, time::Duration};

#[cfg(feature = "agent")]
use std::path::Path;

use serde_json::{json, Value};
#[cfg(feature = "agent")]
use tokio::process::Child;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
    time::timeout,
};
use uuid::Uuid;

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let folder = std::env::temp_dir().join(format!("rf-agent-fixture-{}", Uuid::new_v4()));
        std::fs::create_dir(&folder).unwrap();
        Self(folder)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(feature = "agent")]
#[tokio::test]
async fn agent_kit_init_migrates_an_offline_project_and_installs_opted_in_editor() {
    let scratch = Scratch::new();
    let project = scratch.0.join("agent project");
    let kit = env!("CARGO_BIN_EXE_rf-agent-kit");
    let initialized = Command::new(kit)
        .arg("init")
        .arg(&project)
        .args(["--editor", "cursor"])
        .env("OPENAI_API_KEY", "secret-inherited-by-the-process")
        .output()
        .await
        .unwrap();
    assert!(initialized.status.success(), "{:?}", initialized);
    let config: Value =
        serde_json::from_slice(&std::fs::read(project.join(".cursor/mcp.json")).unwrap()).unwrap();
    assert!(config["mcpServers"]["rustforge-boost"]["command"]
        .as_str()
        .unwrap()
        .contains("rf-boost"));
    assert!(config["mcpServers"]["rustforge-boost"]["args"]
        .as_array()
        .unwrap()
        .contains(&json!(project.canonicalize().unwrap())));
    let example = std::fs::read_to_string(project.join(".env.example")).unwrap();
    assert!(example.contains("RF_AGENT_PROVIDER=local"));
    assert!(!example.contains("secret-inherited"));
    assert!(!project.join(".env").exists());

    let database = sqlx::SqlitePool::connect_with(
        sqlx::sqlite::SqliteConnectOptions::new()
            .filename(project.join("agent-kit.sqlite"))
            .read_only(true),
    )
    .await
    .unwrap();
    let migrated: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sqlite_schema WHERE type = 'table' AND name = 'rf_converse_jobs'",
    )
    .fetch_one(&database)
    .await
    .unwrap();
    assert_eq!(migrated, 1);
    database.close().await;

    let mut chat = Command::new(kit)
        .arg("chat")
        .current_dir(&project)
        .env_clear()
        .env("RF_AGENT_PROVIDER", "local")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut input = chat.stdin.take().unwrap();
    input.write_all(b"test the starter\n").await.unwrap();
    drop(input);
    let reply = timeout(Duration::from_secs(10), chat.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(reply.status.success());
    assert!(String::from_utf8(reply.stdout)
        .unwrap()
        .contains("Local reply 1: test the starter"));

    std::fs::write(project.join("README.md"), "# User-owned contents").unwrap();
    let existing = Command::new(kit)
        .arg("init")
        .arg(&project)
        .output()
        .await
        .unwrap();
    assert!(!existing.status.success());
    assert_eq!(
        std::fs::read_to_string(project.join("README.md")).unwrap(),
        "# User-owned contents"
    );
}

#[cfg(feature = "diagnostics")]
#[tokio::test]
async fn boost_preflights_local_diagnostics_and_resolves_paths_from_project() {
    let scratch = Scratch::new();
    let project = scratch.0.join("project");
    std::fs::create_dir(&project).unwrap();
    std::fs::write(project.join("Cargo.toml"), "[workspace]\n").unwrap();
    let boost = env!("CARGO_BIN_EXE_rf-boost");
    let command = |operation: &str| {
        let mut command = Command::new(boost);
        command
            .current_dir(&scratch.0)
            .arg(operation)
            .arg("--project")
            .arg(&project)
            .args(["--app-log", "diagnostics.jsonl"]);
        command
    };
    let invalid = command("install")
        .args(["--editor", "cursor"])
        .output()
        .await
        .unwrap();
    assert!(!invalid.status.success());
    assert!(!project.join(".cursor").exists());

    std::fs::write(project.join("diagnostics.jsonl"), b"{\"level\":\"info\"}\n").unwrap();
    let installed = command("install")
        .args(["--editor", "cursor"])
        .output()
        .await
        .unwrap();
    assert!(installed.status.success(), "{:?}", installed);
    let config: Value =
        serde_json::from_slice(&std::fs::read(project.join(".cursor/mcp.json")).unwrap()).unwrap();
    let entry = &config["mcpServers"]["rustforge-boost"];
    let args = entry["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap())
        .collect::<Vec<_>>();
    assert!(args
        .windows(2)
        .any(|pair| pair == ["--app-log", "diagnostics.jsonl"]));
    let doctor = Command::new(entry["command"].as_str().unwrap())
        .current_dir(&scratch.0)
        .arg("doctor")
        .args(&args[1..])
        .output()
        .await
        .unwrap();
    assert!(doctor.status.success(), "{:?}", doctor);
    let report: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    assert!(report["tools"]
        .as_array()
        .unwrap()
        .contains(&json!("read_log_entries")));
}

#[tokio::test]
async fn boost_install_preserves_editor_config_and_stdio_tools_read_local_docs() {
    let scratch = Scratch::new();
    let project = &scratch.0;
    std::fs::write(project.join("Cargo.toml"), "[workspace]\n").unwrap();
    std::fs::write(
        project.join("README.md"),
        "# Ember records\n\nIndexing notes for an Ember archive.\n",
    )
    .unwrap();
    std::fs::write(
        project.join(".mcp.json"),
        r#"{"mcpServers":{"existing":{"command":"unchanged"}}}"#,
    )
    .unwrap();
    let boost = std::env::var_os("RF_TEST_BOOST_EXE")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_rf-boost").into());
    std::fs::write(
        project.join("routes.json"),
        r#"[{"method":"GET","path":"/ember/{id}","name":"ember.show"}]"#,
    )
    .unwrap();
    let installed = Command::new(boost)
        .args(["install", "--editor", "claude", "--project"])
        .arg(project)
        .arg("--allow-rule-writes")
        .arg("--allow-doc-search")
        .args(["--routes", "routes.json"])
        .output()
        .await
        .unwrap();
    assert!(
        installed.status.success(),
        "{}",
        String::from_utf8_lossy(&installed.stderr)
    );
    let config: Value =
        serde_json::from_slice(&std::fs::read(project.join(".mcp.json")).unwrap()).unwrap();
    assert_eq!(config["mcpServers"]["existing"]["command"], "unchanged");
    assert!(project.join(".ai/guidelines/rustforge.md").is_file());
    let guidelines = project.join(".ai/guidelines/rustforge.md");
    std::fs::write(&guidelines, "# Custom project guidance").unwrap();
    let upgrade = Command::new(
        std::env::var_os("RF_TEST_BOOST_EXE")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_rf-boost").into()),
    )
    .args(["upgrade", "--editor", "claude", "--project"])
    .arg(project)
    .output()
    .await
    .unwrap();
    assert!(
        upgrade.status.success(),
        "{}",
        String::from_utf8_lossy(&upgrade.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(guidelines).unwrap(),
        "# Custom project guidance"
    );
    let after: Value =
        serde_json::from_slice(&std::fs::read(project.join(".mcp.json")).unwrap()).unwrap();
    assert_eq!(after, config);
    let rules = project.join(".ai/rules");
    std::fs::create_dir_all(&rules).unwrap();
    std::fs::write(
        rules.join("index.md"),
        "# Team rule index\n\nPreserve my introduction.",
    )
    .unwrap();
    let entry = &config["mcpServers"]["rustforge-boost"];
    let mut child = Command::new(entry["command"].as_str().unwrap())
        .args(
            entry["args"]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item.as_str().unwrap()),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut incoming = child.stdin.take().unwrap();
    let mut replies = BufReader::new(child.stdout.take().unwrap()).lines();
    for (id, method, params) in [
        (
            1,
            "initialize",
            json!({"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"fixture","version":"1"}}),
        ),
        (
            2,
            "tools/call",
            json!({"name":"search_docs","arguments":{"query":"Ember"}}),
        ),
        (
            3,
            "tools/call",
            json!({"name":"record_rule","arguments":{"name":"review","markdown":"# Review\nRun the workspace checks."}}),
        ),
        (
            4,
            "resources/read",
            json!({"uri":"rustforge://rules/review"}),
        ),
        (5, "tools/call", json!({"name":"documentation_index"})),
        (
            6,
            "tools/call",
            json!({"name":"list_routes","arguments":{"method":"GET"}}),
        ),
        (
            7,
            "resources/read",
            json!({"uri":"rustforge://rules/index"}),
        ),
        (
            8,
            "tools/call",
            json!({"name":"record_rule","arguments":{
                "name":"scoped","glob":"src/**","markdown":"# Scoped\nDescribe the fixture."
            }}),
        ),
        (
            9,
            "tools/call",
            json!({"name":"record_rule","arguments":{
                "name":"scoped","glob":"src/**","markdown":"# Scoped\nDescribe the fixture."
            }}),
        ),
    ] {
        let content = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        incoming
            .write_all(format!("{content}\n").as_bytes())
            .await
            .unwrap();
        incoming.flush().await.unwrap();
        let reply = timeout(Duration::from_secs(10), replies.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let reply: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(reply["id"], id);
        match id {
            2 => assert_eq!(
                reply["result"]["structuredContent"]["matches"][0]["path"],
                "README.md"
            ),
            3 => assert_eq!(
                reply["result"]["structuredContent"]["path"],
                ".ai/rules/review.md"
            ),
            4 => assert_eq!(
                reply["result"]["contents"][0]["text"],
                "# Review\nRun the workspace checks."
            ),
            5 => assert_eq!(
                reply["result"]["structuredContent"]["documents"][0]["title"],
                "Ember records"
            ),
            6 => assert_eq!(
                reply["result"]["structuredContent"]["routes"][0]["path"],
                "/ember/{id}"
            ),
            7 => assert!(reply["result"]["contents"][0]["text"]
                .as_str()
                .unwrap()
                .contains("[review](review.md)")),
            8 | 9 => assert_eq!(
                reply["result"]["structuredContent"]["path"],
                ".ai/rules/scoped.md"
            ),
            _ => assert_eq!(reply["result"]["protocolVersion"], "2025-11-25"),
        }
    }
    let index = std::fs::read_to_string(rules.join("index.md")).unwrap();
    assert!(index.contains("Preserve my introduction."));
    assert_eq!(index.matches("[scoped](scoped.md)").count(), 1);
    assert!(index.contains("`src/**`"));
    drop(incoming);
    assert!(timeout(Duration::from_secs(10), child.wait())
        .await
        .unwrap()
        .unwrap()
        .success());
}

#[tokio::test]
async fn boost_installs_selected_editor_profiles_and_preserves_project_guidance() {
    let scratch = Scratch::new();
    let root = &scratch.0;
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"fixture-app\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("AGENTS.md"),
        "# Local guidance\nKeep this instruction.\n",
    )
    .unwrap();
    std::fs::create_dir(root.join(".codex")).unwrap();
    std::fs::write(
        root.join(".codex/config.toml"),
        "# fixture settings\napproval_policy = \"on-request\"\n\n[mcp_servers.existing]\ncommand = \"preserved\"\n",
    ).unwrap();
    std::fs::write(
        root.join("routes.json"),
        r#"[{"method":"GET","path":"/reports/{id}","name":"report.show"}]"#,
    )
    .unwrap();
    let executable = env!("CARGO_BIN_EXE_rf-boost");
    for (editor, path) in [
        ("claude", ".mcp.json"),
        ("cursor", ".cursor/mcp.json"),
        ("vscode", ".vscode/mcp.json"),
        ("junie", ".junie/mcp/mcp.json"),
        ("codex", ".codex/config.toml"),
    ] {
        let install = || {
            let mut command = Command::new(executable);
            command
                .args(["install", "--editor", editor, "--project"])
                .arg(root)
                .args(["--allow-doc-search", "--routes", "routes.json"]);
            command
        };
        let result = install().output().await.unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let config = std::fs::read_to_string(root.join(path)).unwrap();
        assert!(config.contains("rustforge-boost"));
        assert!(config.contains("routes.json"));
        let result = install().output().await.unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let result = Command::new(executable)
            .args(["update", "--editor", editor, "--project"])
            .arg(root)
            .output()
            .await
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(std::fs::read_to_string(root.join(path)).unwrap(), config);
        let (command, args) = if editor == "codex" {
            let toml = config.parse::<toml_edit::DocumentMut>().unwrap();
            let entry = &toml["mcp_servers"]["rustforge-boost"];
            (
                entry["command"].as_str().unwrap().to_owned(),
                entry["args"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|value| value.as_str().unwrap().to_owned())
                    .collect::<Vec<_>>(),
            )
        } else {
            let document: Value = serde_json::from_str(&config).unwrap();
            let field = if editor == "vscode" {
                "servers"
            } else {
                "mcpServers"
            };
            let entry = &document[field]["rustforge-boost"];
            (
                entry["command"].as_str().unwrap().to_owned(),
                entry["args"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|value| value.as_str().unwrap().to_owned())
                    .collect(),
            )
        };
        let mut server = Command::new(command)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut writer = server.stdin.take().unwrap();
        let mut reader = BufReader::new(server.stdout.take().unwrap()).lines();
        writer.write_all(concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-11-25\"}}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n",
        ).as_bytes()).await.unwrap();
        writer.flush().await.unwrap();
        let opened: Value = serde_json::from_str(
            &timeout(Duration::from_secs(5), reader.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(opened["result"]["protocolVersion"], "2025-11-25");
        let reply: Value = serde_json::from_str(
            &timeout(Duration::from_secs(5), reader.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        let tools = reply["result"]["tools"].as_array().unwrap();
        assert!(
            tools.iter().any(|tool| tool["name"] == "list_routes"),
            "{editor}"
        );
        assert!(
            tools
                .iter()
                .any(|tool| tool["name"] == "documentation_index"),
            "{editor}"
        );
        drop(writer);
        assert!(timeout(Duration::from_secs(5), server.wait())
            .await
            .unwrap()
            .unwrap()
            .success());
    }
    let codex = std::fs::read_to_string(root.join(".codex/config.toml")).unwrap();
    assert!(codex.contains("# fixture settings"));
    assert!(codex.contains("approval_policy = \"on-request\""));
    assert!(codex.contains("command = \"preserved\""));
    let guidelines = std::fs::read_to_string(root.join("AGENTS.md")).unwrap();
    assert!(guidelines.contains("Keep this instruction."));
    assert_eq!(guidelines.matches("rustforge-boost:begin").count(), 1);
    let doctor = Command::new(executable)
        .args(["doctor", "--project"])
        .arg(root)
        .args(["--allow-doc-search", "--routes", "routes.json"])
        .output()
        .await
        .unwrap();
    assert!(
        doctor.status.success(),
        "{}",
        String::from_utf8_lossy(&doctor.stderr)
    );
    let status: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    assert!(status["tools"]
        .as_array()
        .unwrap()
        .contains(&json!("list_routes")));
    assert!(!status["tools"]
        .as_array()
        .unwrap()
        .contains(&json!("record_rule")));
}

#[cfg(feature = "agent")]
const TEST_BEARER: &str = "local-starter-fixture-bearer";

#[cfg(feature = "agent")]
fn starter_command() -> Command {
    let executable = std::env::var_os("RF_TEST_AGENT_KIT_EXE")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_rf-agent-kit").into());
    let mut command = Command::new(executable);
    for (key, _) in std::env::vars_os() {
        if key.to_str().is_some_and(|key| {
            [
                "RF_AGENT_",
                "RF_SLACK_",
                "RF_TELEGRAM_",
                "RF_GITHUB_",
                "RF_TEAMS_",
            ]
            .into_iter()
            .any(|prefix| key.starts_with(prefix))
        }) {
            command.env_remove(key);
        }
    }
    command
}

#[cfg(feature = "agent")]
async fn starter(database: &Path, command: &str) -> (Child, String) {
    let mut child = starter_command()
        .arg(command)
        .env("RF_AGENT_DATABASE", database)
        .env("RF_AGENT_PROVIDER", "local")
        .env("RF_AGENT_LISTEN", "127.0.0.1:0")
        .env("RF_AGENT_WEB_TOKEN", TEST_BEARER)
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let line = timeout(
        Duration::from_secs(10),
        BufReader::new(stdout).lines().next_line(),
    )
    .await
    .unwrap()
    .unwrap()
    .unwrap();
    let address = line.strip_prefix("Listening on ").unwrap();
    (child, format!("http://{address}"))
}

#[cfg(feature = "agent")]
async fn send_message(client: &reqwest::Client, base: &str, id: &str, text: &str) -> String {
    let endpoint = format!("{base}/converse/assistant/web");
    let response = client
        .post(&endpoint)
        .bearer_auth(TEST_BEARER)
        .json(&json!({"thread_id":"fixture-thread","event_id":id,"text":text}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::ACCEPTED);
    let receipt: Value = response.json().await.unwrap();
    let url = format!("{endpoint}/jobs/{}", receipt["id"].as_str().unwrap());
    timeout(Duration::from_secs(10), async {
        loop {
            let result = client
                .get(&url)
                .bearer_auth(TEST_BEARER)
                .send()
                .await
                .unwrap();
            let status: Value = result.json().await.unwrap();
            match status["phase"].as_str() {
                Some("completed") => return status["reply"].as_str().unwrap().to_owned(),
                Some("failed") => panic!("starter job failed: {status}"),
                _ => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
    })
    .await
    .unwrap()
}

#[cfg(feature = "agent")]
#[tokio::test]
async fn agent_kit_serves_web_chat_and_restores_worker_and_history_after_restart() {
    let scratch = Scratch::new();
    let database = scratch.0.join("starter.sqlite");
    let (mut server, base) = starter(&database, "serve").await;
    let http = reqwest::Client::new();
    let webpage = http.get(&base).send().await.unwrap();
    assert!(webpage.headers().contains_key("content-security-policy"));
    assert!(webpage.text().await.unwrap().contains("Access token"));
    assert_eq!(
        send_message(&http, &base, "one", "Initial message").await,
        "Local reply 1: Initial message"
    );
    server.kill().await.unwrap();
    let (mut restarted, base) = starter(&database, "serve").await;
    assert_eq!(
        send_message(&http, &base, "two", "Follow-up").await,
        "Local reply 2: Follow-up"
    );
    let history = format!("{base}/web/threads/fixture-thread/turns");
    assert_eq!(
        http.get(&history).send().await.unwrap().status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
    let response = http
        .get(&history)
        .bearer_auth(TEST_BEARER)
        .send()
        .await
        .unwrap();
    assert_eq!(response.headers()["cache-control"], "private, no-store");
    let history_page: Value = response.error_for_status().unwrap().json().await.unwrap();
    assert_eq!(history_page["turns"][0]["prompt"], "Initial message");
    assert_eq!(
        history_page["turns"][1]["reply"],
        "Local reply 2: Follow-up"
    );
    let before = history_page["turns"][1]["sequence"].as_i64().unwrap();
    let earlier: Value = http
        .get(format!("{history}?before={before}"))
        .bearer_auth(TEST_BEARER)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(earlier["turns"].as_array().unwrap().len(), 1);
    assert_eq!(earlier["turns"][0]["prompt"], "Initial message");
    restarted.kill().await.unwrap();
}

#[cfg(feature = "agent")]
#[tokio::test]
async fn agent_kit_refuses_insecure_provider_urls_and_unattended_mcp_by_default() {
    let provider = starter_command()
        .arg("serve")
        .env("RF_AGENT_PROVIDER", "compatible")
        .env("RF_AGENT_BASE_URL", "http://outside.example.test/v1")
        .output()
        .await
        .unwrap();
    assert!(!provider.status.success());
    assert!(String::from_utf8_lossy(&provider.stderr).contains("RF_AGENT_BASE_URL must be HTTPS"));

    let mcp = starter_command()
        .arg("serve")
        .env("RF_AGENT_PROVIDER", "local")
        .env("RF_AGENT_MCP_URL", "http://127.0.0.1:1/mcp")
        .env("RF_AGENT_MCP_TOOLS", "fixture_only")
        .output()
        .await
        .unwrap();
    assert!(!mcp.status.success());
    assert!(String::from_utf8_lossy(&mcp.stderr).contains("RF_AGENT_MCP_READ_ONLY"));
}

#[cfg(feature = "agent")]
#[tokio::test]
async fn independent_http_and_two_worker_processes_share_durable_inbox() {
    let scratch = Scratch::new();
    let database = scratch.0.join("multiprocess.sqlite");
    let (mut receiver, base) = starter(&database, "serve-http").await;
    let client = reqwest::Client::new();
    let endpoint = format!("{base}/converse/assistant/web");
    let request = json!({"thread_id":"cross-process","event_id":"test-once","text":"Stored before worker startup"});
    let receipt: Value = client
        .post(&endpoint)
        .bearer_auth(TEST_BEARER)
        .json(&request)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let status = format!("{endpoint}/jobs/{}", receipt["id"].as_str().unwrap());
    let job: Value = client
        .get(&status)
        .bearer_auth(TEST_BEARER)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(job["phase"], "pending");

    let worker = || {
        starter_command()
            .arg("worker")
            .env("RF_AGENT_DATABASE", &database)
            .env("RF_AGENT_WEB_TOKEN", TEST_BEARER)
            .env("RF_AGENT_PROVIDER", "local")
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    };
    let mut first = worker();
    let mut second = worker();
    timeout(Duration::from_secs(10), async {
        loop {
            let job: Value = client
                .get(&status)
                .bearer_auth(TEST_BEARER)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            if job["phase"] == "completed" {
                assert_eq!(job["reply"], "Local reply 1: Stored before worker startup");
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap();

    let replay: Value = client
        .post(&endpoint)
        .bearer_auth(TEST_BEARER)
        .json(&request)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(replay["id"], receipt["id"]);
    assert_eq!(replay["duplicate"], true);
    let next = json!({"thread_id":"cross-process","event_id":"next","text":"Second"});
    let receipt: Value = client
        .post(endpoint)
        .bearer_auth(TEST_BEARER)
        .json(&next)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let status = format!(
        "{base}/converse/assistant/web/jobs/{}",
        receipt["id"].as_str().unwrap()
    );
    timeout(Duration::from_secs(10), async {
        loop {
            let job: Value = client
                .get(&status)
                .bearer_auth(TEST_BEARER)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            if job["phase"] == "completed" {
                assert_eq!(job["reply"], "Local reply 2: Second");
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap();
    first.kill().await.unwrap();
    second.kill().await.unwrap();
    receiver.kill().await.unwrap();
}

#[cfg(feature = "agent")]
#[tokio::test]
async fn live_agent_kit_process_recovers_committed_sse_turn_after_restart() {
    let scratch = Scratch::new();
    let database = scratch.0.join("live.sqlite");
    let (mut server, base) = starter(&database, "serve-live").await;
    let client = reqwest::Client::new();
    let script = client
        .get(format!("{base}/chat.js"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(script.contains("/live/threads"));
    assert!(script.contains("Idempotency-Key"));
    let thread: Value = client
        .post(format!("{base}/live/threads"))
        .bearer_auth(TEST_BEARER)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = thread["id"].as_str().unwrap();
    let prompt = |origin: &str, key: &str, revision: i64, text: &str| {
        client
            .post(format!("{origin}/live/threads/{id}/stream"))
            .bearer_auth(TEST_BEARER)
            .header("idempotency-key", key)
            .json(&json!({"prompt":text,"revision":revision}))
    };
    let first = prompt(&base, "first", 0, "First message")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(first.contains("Local reply 1: First message"));
    assert!(first.contains("event: commit"));
    server.kill().await.unwrap();
    let (mut restarted, base) = starter(&database, "serve-live").await;
    let replay = prompt(&base, "first", 0, "First message")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        replay.contains("event: commit")
            && replay.contains("data: {\"revision\":1}")
            && replay.contains("id: 1")
    );
    assert!(!replay.contains("event: progress"));
    let second = prompt(&base, "second", 1, "Follow-up")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(second.contains("Local reply 2: Follow-up"));
    restarted.kill().await.unwrap();
}

#[cfg(feature = "agent")]
#[tokio::test]
async fn agent_kit_doctor_and_setup_are_local_idempotent_and_readiness_tracks_sqlite() {
    let scratch = Scratch::new();
    let database = scratch.0.join("doctor.sqlite");
    for _ in 0..2 {
        let doctor = starter_command()
            .arg("doctor")
            .env("RF_AGENT_DATABASE", &database)
            .env("RF_AGENT_PROVIDER", "local")
            .env("RF_AGENT_WEB_TOKEN", TEST_BEARER)
            .output()
            .await
            .unwrap();
        assert!(
            doctor.status.success(),
            "{}",
            String::from_utf8_lossy(&doctor.stderr)
        );
        assert!(!String::from_utf8_lossy(&doctor.stdout).contains(TEST_BEARER));
        let report: Value = serde_json::from_slice(&doctor.stdout).unwrap();
        assert_eq!(report["connections"], json!(["web"]));
        assert_eq!(report["status"], "ready");
        assert!(
            !database.exists(),
            "doctor must leave SQLite state unchanged"
        );
    }
    let setup = starter_command()
        .args([
            "setup",
            "telegram",
            "https://fixture.example/bots",
            "--json",
        ])
        .output()
        .await
        .unwrap();
    assert!(setup.status.success());
    let report: Value = serde_json::from_slice(&setup.stdout).unwrap();
    assert_eq!(
        report["callback_url"],
        "https://fixture.example/bots/converse/assistant/telegram"
    );
    assert_eq!(report["method"], "POST");
    assert_eq!(
        report["required_environment"],
        json!(["RF_TELEGRAM_BOT_TOKEN", "RF_TELEGRAM_WEBHOOK_TOKEN"])
    );

    let (mut process, base) = starter(&database, "serve-http").await;
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(3))
        .build()
        .unwrap();
    let ready: Value = http
        .get(format!("{base}/ready"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ready, json!({"status":"ready"}));
    let db = sqlx::SqlitePool::connect_with(
        sqlx::sqlite::SqliteConnectOptions::new().filename(&database),
    )
    .await
    .unwrap();
    sqlx::query("DROP TABLE rf_converse_jobs")
        .execute(&db)
        .await
        .unwrap();
    let unavailable = http.get(format!("{base}/ready")).send().await.unwrap();
    assert_eq!(
        unavailable.status(),
        reqwest::StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        unavailable.json::<Value>().await.unwrap(),
        json!({"status":"unavailable"})
    );
    db.close().await;
    process.kill().await.unwrap();
}

#[cfg(feature = "agent")]
#[tokio::test]
async fn agent_kit_named_mcp_profiles_discover_only_authorized_local_tools() {
    use rf_mcp::{HttpOptions, McpAccess, McpConfig, McpServer, ToolBuilder};
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    let scratch = Scratch::new();
    let database = scratch.0.join("named.sqlite");
    let requests = Arc::new(AtomicUsize::new(0));
    let server = McpServer::isolated(McpConfig::new("named-profile-fixture"));
    server.tools().register(
        ToolBuilder::new("read_summary", |_| {
            Box::pin(async { Ok(json!({"records":1})) })
        })
        .build(),
    );
    server.tools().register(
        ToolBuilder::new("private_admin", |_| {
            Box::pin(async { panic!("starter must not call an unauthorized tool") })
        })
        .build(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let options = HttpOptions::new(&address.to_string()).unwrap().authorized({
        let requests = requests.clone();
        move |headers| {
            let token = headers.get("authorization")?.to_str().ok()?;
            if token != "Bearer fixture-named-token" {
                return None;
            }
            requests.fetch_add(1, Ordering::Relaxed);
            Some(McpAccess::new("fixture:named-starter").allow_tool("read_summary"))
        }
    });
    let app = server.http_router(options);
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mcp_url = format!("http://{address}/mcp");
    let configured = || {
        let mut command = starter_command();
        command
            .env("RF_AGENT_PROVIDER", "local")
            .env("RF_AGENT_LISTEN", "127.0.0.1:0")
            .env("RF_AGENT_WEB_TOKEN", TEST_BEARER)
            .env("RF_AGENT_MCP_READ_ONLY", "1")
            .env("RF_AGENT_DATABASE", &database);
        for profile in ["GITHUB", "LINEAR", "PLAYWRIGHT"] {
            command
                .env(format!("RF_AGENT_MCP_{profile}_URL"), &mcp_url)
                .env(format!("RF_AGENT_MCP_{profile}_TOOLS"), "read_summary")
                .env(
                    format!("RF_AGENT_MCP_{profile}_TOKEN"),
                    "fixture-named-token",
                );
        }
        command
    };
    let report = configured().arg("doctor").output().await.unwrap();
    assert!(report.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&report.stdout).unwrap()["mcp_clients"],
        json!(["github", "linear", "playwright"])
    );
    assert_eq!(requests.load(Ordering::Relaxed), 0);

    let mut receiver = configured()
        .arg("serve-http")
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let address_line = timeout(
        Duration::from_secs(10),
        BufReader::new(receiver.stdout.take().unwrap())
            .lines()
            .next_line(),
    )
    .await
    .unwrap()
    .unwrap()
    .unwrap();
    assert!(address_line.starts_with("Listening on 127.0.0.1:"));
    assert!(requests.load(Ordering::Relaxed) >= 6);
    receiver.kill().await.unwrap();

    let denied = configured()
        .env("RF_AGENT_MCP_GITHUB_TOOLS", "private_admin")
        .arg("serve-http")
        .output()
        .await
        .unwrap();
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("private_admin"));
    task.abort();
}

#[cfg(feature = "agent")]
#[tokio::test]
async fn agent_kit_lists_and_dispatches_named_schedules_to_a_separate_worker() {
    let scratch = Scratch::new();
    let database = scratch.0.join("scheduled.sqlite");
    let config = scratch.0.join("schedules.json");
    std::fs::write(
        &config,
        json!([{
            "name":"daily", "connection":"web", "tenant":"starter-kit", "owner":"web-admin",
            "thread":"fixture-schedule", "destination":{}, "prompt":"private schedule prompt",
            "time":"09:00", "zone":"Europe/Zurich", "days":"weekdays"
        }])
        .to_string(),
    )
    .unwrap();
    let schedule_command = || {
        let mut command = starter_command();
        command
            .env("RF_AGENT_DATABASE", &database)
            .env("RF_AGENT_PROVIDER", "local")
            .env("RF_AGENT_WEB_TOKEN", TEST_BEARER)
            .env("RF_AGENT_SCHEDULE_FILE", &config)
            .arg("schedule");
        command
    };
    let list = schedule_command().arg("list").output().await.unwrap();
    assert!(
        list.status.success(),
        "{}",
        String::from_utf8_lossy(&list.stderr)
    );
    let listing: Value = serde_json::from_slice(&list.stdout).unwrap();
    assert_eq!(listing[0]["zone"], "Europe/Zurich");
    assert_eq!(listing[0]["name"], "daily");
    assert!(!String::from_utf8_lossy(&list.stdout).contains("private schedule prompt"));

    let mut expected_id = None;
    for duplicate in [false, true] {
        let run = schedule_command()
            .args(["run", "daily", "deployment-1"])
            .output()
            .await
            .unwrap();
        assert!(
            run.status.success(),
            "{}",
            String::from_utf8_lossy(&run.stderr)
        );
        let receipt: Value = serde_json::from_slice(&run.stdout).unwrap();
        assert_eq!(receipt[0]["duplicate"], duplicate);
        let id = receipt[0]["id"].as_str().unwrap().to_owned();
        if duplicate {
            assert_eq!(Some(&id), expected_id.as_ref());
        } else {
            expected_id = Some(id);
        }
    }
    let (mut server, base) = starter(&database, "serve").await;
    let url = format!(
        "{base}/converse/assistant/web/jobs/{}",
        expected_id.unwrap()
    );
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let reply = timeout(Duration::from_secs(10), async {
        loop {
            let response = client
                .get(&url)
                .bearer_auth(TEST_BEARER)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json::<Value>()
                .await
                .unwrap();
            match response["phase"].as_str() {
                Some("completed") => break response["reply"].as_str().unwrap().to_owned(),
                Some("failed") => panic!("scheduled turn failed"),
                _ => tokio::time::sleep(Duration::from_millis(30)).await,
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(reply, "Local reply 1: private schedule prompt");
    server.kill().await.unwrap();
}
