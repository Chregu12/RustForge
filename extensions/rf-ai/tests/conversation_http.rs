use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rf_ai::{
    AiError, AnthropicProvider, ApprovalDecision, ApprovalPhase, ConversationError,
    ConversationStore, Conversations, ReviewedTurn, Tool,
};
use serde_json::{json, Value};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{mpsc, oneshot, Notify},
    task::JoinHandle,
    time::timeout,
};
use uuid::Uuid;

const WAIT: Duration = Duration::from_secs(8);

struct DatabaseFile {
    directory: PathBuf,
    file: PathBuf,
}

impl DatabaseFile {
    fn new() -> Self {
        let directory = std::env::temp_dir().join(format!("rf-ai-{}", Uuid::new_v4()));
        fs::create_dir(&directory).unwrap();
        let file = directory.join("conversations.sqlite");
        Self { directory, file }
    }

    fn path(&self) -> &Path {
        &self.file
    }
}

impl Drop for DatabaseFile {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.directory);
    }
}

struct Fixture {
    url: String,
    requests: mpsc::Receiver<Captured>,
    task: JoinHandle<()>,
}

impl Fixture {
    async fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (sender, requests) = mpsc::channel(8);
        let task = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let sender = sender.clone();
                tokio::spawn(async move { serve_request(socket, sender).await });
            }
        });
        Self {
            url,
            requests,
            task,
        }
    }

    fn provider(&self) -> AnthropicProvider {
        AnthropicProvider::new("fixture-api-key").with_base_url(&self.url)
    }

    async fn next(&mut self) -> Captured {
        timeout(WAIT, self.requests.recv()).await.unwrap().unwrap()
    }

    async fn assert_no_request(&mut self) {
        assert!(timeout(Duration::from_millis(100), self.requests.recv())
            .await
            .is_err());
    }

    async fn reply(&mut self, text: &str) -> Value {
        let captured = self.next().await;
        let payload = captured.payload.clone();
        captured.text_response(text);
        payload
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Captured {
    headers: String,
    payload: Value,
    response: oneshot::Sender<String>,
}

impl Captured {
    fn tool_response(self, content: Value) {
        self.respond(
            "200 OK",
            "",
            json!({
                "role": "assistant",
                "stop_reason": "tool_use",
                "content": content,
            }),
        );
    }

    fn text_response(self, text: &str) {
        self.respond(
            "200 OK",
            "",
            json!({
                "id": "fixture-message",
                "model": "fixture-model",
                "role": "assistant",
                "stop_reason": "end_turn",
                "usage": {"input_tokens":7,"output_tokens":3},
                "content": [{"type":"text","text":text}],
            }),
        );
    }

    fn respond(self, status: &str, headers: &str, body: Value) {
        let body = body.to_string();
        self.response
            .send(format!(
                "HTTP/1.1 {status}\r\n{headers}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            ))
            .unwrap();
    }
}

async fn serve_request(mut socket: TcpStream, sender: mpsc::Sender<Captured>) {
    let mut request = Vec::new();
    let mut buffer = [0_u8; 1024];
    let headers_end = loop {
        let bytes = socket.read(&mut buffer).await.unwrap();
        if bytes == 0 {
            return;
        }
        request.extend_from_slice(&buffer[..bytes]);
        if let Some(end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
            break end + 4;
        }
    };
    let headers = String::from_utf8(request[..headers_end].to_vec()).unwrap();
    let content_length = headers
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .map_or(0, |(_, value)| value.trim().parse::<usize>().unwrap());
    let mut body = request.split_off(headers_end);
    while body.len() < content_length {
        let bytes = socket.read(&mut buffer).await.unwrap();
        if bytes == 0 {
            return;
        }
        body.extend_from_slice(&buffer[..bytes]);
    }
    let payload = serde_json::from_slice(&body[..content_length]).unwrap_or(Value::Null);
    let (response, response_rx) = oneshot::channel();
    if sender
        .send(Captured {
            headers,
            payload,
            response,
        })
        .await
        .is_ok()
    {
        if let Ok(response) = response_rx.await {
            let _ = socket.write_all(response.as_bytes()).await;
        }
    }
}

async fn worker(
    fixture: &Fixture,
    database: &DatabaseFile,
    namespace: &str,
) -> Conversations<AnthropicProvider> {
    Conversations::new(
        fixture.provider(),
        ConversationStore::open(database.path()).await.unwrap(),
        namespace,
    )
    .unwrap()
    .model("fixture-model")
    .system("fixture assistant")
}

#[tokio::test]
async fn persists_history_across_reopen_and_scopes_every_operation() {
    let mut fixture = Fixture::start().await;
    let database = DatabaseFile::new();

    let first_worker = worker(&fixture, &database, "sales").await;
    let alice = first_worker.for_user("tenant-1:alice").unwrap();
    let thread = alice.start().await.unwrap();
    let (turn, request) = tokio::join!(
        alice.send(thread.id, "My name is Ada."),
        fixture.reply("Hello, Ada!")
    );
    assert_eq!(turn.unwrap().revision, 1);
    assert_eq!(
        request["messages"],
        json!([{"role":"user","content":[{"type":"text","text":"My name is Ada."}]}])
    );
    drop(first_worker);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(database.path()).unwrap().permissions().mode() & 0o077,
            0
        );
    }

    let reopened = worker(&fixture, &database, "sales").await;
    let alice = reopened.for_user("tenant-1:alice").unwrap();
    let bob = reopened.for_user("tenant-1:bob").unwrap();
    let different_namespace = worker(&fixture, &database, "support").await;
    assert!(matches!(
        bob.thread(thread.id).await,
        Err(ConversationError::NotFound)
    ));
    assert!(matches!(
        bob.history(thread.id, 0).await,
        Err(ConversationError::NotFound)
    ));
    assert!(matches!(
        bob.send(thread.id, "read Ada's history").await,
        Err(ConversationError::NotFound)
    ));
    assert!(matches!(
        different_namespace
            .for_user("tenant-1:alice")
            .unwrap()
            .send(thread.id, "read Ada's history")
            .await,
        Err(ConversationError::NotFound)
    ));
    assert!(matches!(
        reopened.for_user(" "),
        Err(ConversationError::InvalidScope)
    ));

    let (turn, request) = tokio::join!(
        alice.send_if_revision(thread.id, 1, "What's my name?"),
        fixture.reply("Ada.")
    );
    let turn = turn.unwrap();
    assert_eq!(turn.revision, 2);
    assert_eq!(turn.response.usage.output_tokens, 3);
    assert_eq!(request["system"], "fixture assistant");
    assert_eq!(
        request["messages"],
        json!([
            {"role":"user","content":[{"type":"text","text":"My name is Ada."}]},
            {"role":"assistant","content":[{"type":"text","text":"Hello, Ada!"}]},
            {"role":"user","content":[{"type":"text","text":"What's my name?"}]}
        ])
    );
    assert_eq!(alice.history(thread.id, 1).await.unwrap(), [turn]);
}

#[tokio::test]
async fn rejects_parallel_turns_and_releases_after_provider_failure() {
    let mut fixture = Fixture::start().await;
    let database = DatabaseFile::new();
    let first_worker = worker(&fixture, &database, "sales").await;
    let other_worker = worker(&fixture, &database, "sales").await;
    let first = first_worker.for_user("alice").unwrap();
    let other = other_worker.for_user("alice").unwrap();
    let thread = first.start().await.unwrap();

    let mut in_flight = Box::pin(first.send(thread.id, "this turn fails"));
    let request = tokio::select! {
        result = &mut in_flight => panic!("provider turn completed too early: {result:?}"),
        request = fixture.next() => request,
    };
    assert!(matches!(
        other.send(thread.id, "concurrent turn").await,
        Err(ConversationError::Busy)
    ));
    assert!(other.history(thread.id, 0).await.unwrap().is_empty());
    request.respond(
        "503 Service Unavailable",
        "",
        json!({"error":"possibly sensitive prompt"}),
    );
    let error = in_flight.await.unwrap_err();
    assert_eq!(error.to_string(), "chat provider failed");
    assert!(matches!(
        error,
        ConversationError::Provider(AiError::Api { status: 503, .. })
    ));
    assert_eq!(other.thread(thread.id).await.unwrap().revision, 0);

    let (turn, _) = tokio::join!(
        other.send_if_revision(thread.id, 0, "retry"),
        fixture.reply("recovered")
    );
    assert_eq!(turn.unwrap().revision, 1);
    assert!(matches!(
        other.send_if_revision(thread.id, 0, "retry").await,
        Err(ConversationError::StaleTurn)
    ));
    fixture.assert_no_request().await;
}

#[tokio::test]
async fn expired_worker_cannot_save_or_release_a_newer_lease() {
    let mut fixture = Fixture::start().await;
    let database = DatabaseFile::new();
    let first_worker = worker(&fixture, &database, "sales").await;
    let second_worker = worker(&fixture, &database, "sales").await;
    let original = first_worker.for_user("alice").unwrap();
    let replacement = second_worker.for_user("alice").unwrap();
    let thread = original.start().await.unwrap();

    let mut first = Box::pin(original.send(thread.id, "stale request"));
    let stale = tokio::select! {
        result = &mut first => panic!("provider turn completed too early: {result:?}"),
        request = fixture.next() => request,
    };
    let pool = SqlitePoolOptions::new()
        .connect_with(SqliteConnectOptions::new().filename(database.path()))
        .await
        .unwrap();
    sqlx::query("UPDATE rf_ai_threads SET lease_until = unixepoch() - 1 WHERE id = ?")
        .bind(thread.id.to_string())
        .execute(&pool)
        .await
        .unwrap();

    let mut second = Box::pin(replacement.send(thread.id, "replacement request"));
    let current = tokio::select! {
        result = &mut second => panic!("provider turn completed too early: {result:?}"),
        request = fixture.next() => request,
    };
    stale.text_response("stale answer");
    assert!(matches!(first.await, Err(ConversationError::StaleTurn)));
    assert!(matches!(
        original.send(thread.id, "third request").await,
        Err(ConversationError::Busy)
    ));
    current.text_response("current answer");
    let saved = second.await.unwrap();
    assert_eq!(saved.revision, 1);
    assert_eq!(original.history(thread.id, 0).await.unwrap(), [saved]);
}

#[tokio::test]
async fn provider_redirect_does_not_forward_key_or_commit_turn() {
    let mut fixture = Fixture::start().await;
    let mut destination = Fixture::start().await;
    let database = DatabaseFile::new();
    let worker = worker(&fixture, &database, "sales").await;
    let user = worker.for_user("alice").unwrap();
    let thread = user.start().await.unwrap();

    let mut send = Box::pin(user.send(thread.id, "a private prompt"));
    let request = tokio::select! {
        result = &mut send => panic!("provider turn completed too early: {result:?}"),
        request = fixture.next() => request,
    };
    assert!(request.headers.starts_with("POST /v1/messages HTTP/1.1"));
    assert!(request
        .headers
        .to_ascii_lowercase()
        .contains("x-api-key: fixture-api-key"));
    request.respond(
        "307 Temporary Redirect",
        &format!("Location: {}/leak\r\n", destination.url),
        json!({}),
    );
    assert!(matches!(
        send.await,
        Err(ConversationError::Provider(AiError::Api {
            status: 307,
            ..
        }))
    ));
    destination.assert_no_request().await;
    assert!(user.history(thread.id, 0).await.unwrap().is_empty());
}

#[tokio::test]
async fn invalid_model_reply_and_failed_commit_leave_no_partial_turn() {
    let mut fixture = Fixture::start().await;
    let database = DatabaseFile::new();
    let worker = worker(&fixture, &database, "sales").await;
    let user = worker.for_user("alice").unwrap();
    let thread = user.start().await.unwrap();

    let mut send = Box::pin(user.send(thread.id, "new turn"));
    let request = tokio::select! {
        result = &mut send => panic!("provider turn completed too early: {result:?}"),
        request = fixture.next() => request,
    };
    request.respond(
        "200 OK",
        "",
        json!({
            "role": "user",
            "content": [{"type": "text", "text": "a bad provider reply"}]
        }),
    );
    assert!(matches!(
        send.await,
        Err(ConversationError::InvalidResponse)
    ));

    let pool = SqlitePoolOptions::new()
        .connect_with(SqliteConnectOptions::new().filename(database.path()))
        .await
        .unwrap();
    sqlx::query("CREATE TRIGGER fail_insert BEFORE INSERT ON rf_ai_turns BEGIN SELECT RAISE(ABORT, 'fixture failure'); END")
        .execute(&pool).await.unwrap();
    let (result, _) = tokio::join!(
        user.send(thread.id, "turn with failed commit"),
        fixture.reply("valid reply")
    );
    assert!(matches!(result, Err(ConversationError::Database(_))));
    assert_eq!(user.thread(thread.id).await.unwrap().revision, 0);
    assert!(user.history(thread.id, 0).await.unwrap().is_empty());
    sqlx::query("DROP TRIGGER fail_insert")
        .execute(&pool)
        .await
        .unwrap();

    let (result, request) = tokio::join!(
        user.send(thread.id, "new prompt"),
        fixture.reply("new reply")
    );
    assert_eq!(result.unwrap().revision, 1);
    assert_eq!(request["messages"].as_array().unwrap().len(), 1);
}

fn note_tool() -> Tool {
    Tool::new(
        "save_note",
        "Save a local note after review",
        json!({"type": "object", "required": ["title"], "properties": {"title": {"type": "string"}}}),
    )
}

fn requested_note(title: &str) -> Value {
    json!([{
        "type": "tool_use",
        "id": "toolu_reviewed",
        "name": "save_note",
        "input": {"title": title},
    }])
}

async fn open_fixture_pool(database: &DatabaseFile) -> sqlx::SqlitePool {
    SqlitePoolOptions::new()
        .connect_with(
            SqliteConnectOptions::new()
                .filename(database.path())
                .create_if_missing(true),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn tenant_review_is_durable_and_two_workers_execute_the_tool_only_once() {
    let mut fixture = Fixture::start().await;
    let database = DatabaseFile::new();
    let first = worker(&fixture, &database, "sales").await;
    // Starting the turn advertises the tool but must never execute it.
    let first = first
        .approval_tool(note_tool(), "v1", |_| async {
            panic!("called before approval")
        })
        .unwrap();
    let alice = first.for_tenant("west", "alice").unwrap();
    let thread = alice.start().await.unwrap();
    let (paused, initial) =
        tokio::join!(alice.request_turn(thread.id, 0, "Save the note"), async {
            let captured = fixture.next().await;
            let initial = captured.payload.clone();
            captured.tool_response(requested_note("Zürich's meeting"));
            initial
        });
    let ReviewedTurn::AwaitingApproval(review) = paused.unwrap() else {
        panic!("the tool call must pause the turn");
    };
    assert_eq!(initial["tools"][0]["name"], "save_note");
    assert_eq!(
        initial["tool_choice"],
        json!({"type":"auto","disable_parallel_tool_use":true})
    );
    assert_eq!(review.arguments, json!({"title":"Zürich's meeting"}));
    assert_eq!(review.thread_id, thread.id);
    assert_eq!(review.base_revision, 0);
    assert_eq!(review.phase, ApprovalPhase::Pending);
    assert_eq!(alice.thread(thread.id).await.unwrap().revision, 0);
    assert!(alice.history(thread.id, 0).await.unwrap().is_empty());
    drop(first);

    let pool = open_fixture_pool(&database).await;
    sqlx::query("CREATE TABLE fixture_notes (approval TEXT, tenant TEXT, owner TEXT, title TEXT)")
        .execute(&pool)
        .await
        .unwrap();
    let entered = Arc::new(Notify::new());
    let proceed = Arc::new(Notify::new());
    let approvals = worker(&fixture, &database, "sales")
        .await
        .approval_tool(note_tool(), "v1", {
            let (pool, entered, proceed) = (pool.clone(), entered.clone(), proceed.clone());
            move |call| {
                let (pool, entered, proceed) = (pool.clone(), entered.clone(), proceed.clone());
                async move {
                    entered.notify_one();
                    proceed.notified().await;
                    sqlx::query("INSERT INTO fixture_notes VALUES (?, ?, ?, ?)")
                        .bind(call.approval_id.to_string())
                        .bind(call.tenant)
                        .bind(call.owner)
                        .bind(call.arguments["title"].as_str().unwrap())
                        .execute(&pool)
                        .await
                        .unwrap();
                    Ok("note stored".to_owned())
                }
            }
        })
        .unwrap();
    let other = worker(&fixture, &database, "sales")
        .await
        .approval_tool(note_tool(), "v1", |_| async {
            panic!("replayed tool call")
        })
        .unwrap();
    let alice = approvals.for_tenant("west", "alice").unwrap();
    let concurrent = other.for_tenant("west", "alice").unwrap();
    assert_eq!(
        alice.pending_approval(thread.id).await.unwrap(),
        Some(review.clone())
    );

    for outsider in [
        other.for_tenant("east", "alice").unwrap(),
        other.for_tenant("west", "bob").unwrap(),
        other.for_user("alice").unwrap(),
    ] {
        assert!(matches!(
            outsider.thread(thread.id).await,
            Err(ConversationError::NotFound)
        ));
        assert!(matches!(
            outsider.pending_approval(thread.id).await,
            Err(ConversationError::NotFound)
        ));
        assert!(matches!(
            outsider
                .decide_tool(thread.id, review.id, ApprovalDecision::Approve)
                .await,
            Err(ConversationError::NotFound)
        ));
        assert!(matches!(
            outsider.resume_tool(thread.id, review.id).await,
            Err(ConversationError::NotFound)
        ));
    }
    let same_owner_other_thread = alice.start().await.unwrap();
    assert!(matches!(
        alice
            .decide_tool(
                same_owner_other_thread.id,
                review.id,
                ApprovalDecision::Approve
            )
            .await,
        Err(ConversationError::NotFound)
    ));
    assert!(matches!(
        alice.send_if_revision(thread.id, 0, "skip review").await,
        Err(ConversationError::ApprovalPending)
    ));

    let mut decision = Box::pin(alice.decide_tool(thread.id, review.id, ApprovalDecision::Approve));
    tokio::select! {
        result = &mut decision => panic!("tool completed before being released: {result:?}"),
        wait = timeout(WAIT, entered.notified()) => wait.unwrap(),
    }
    assert_eq!(
        concurrent
            .approval(thread.id, review.id)
            .await
            .unwrap()
            .phase,
        ApprovalPhase::Executing
    );
    assert!(matches!(
        concurrent
            .decide_tool(thread.id, review.id, ApprovalDecision::Approve)
            .await,
        Err(ConversationError::ApprovalAlreadyDecided)
    ));
    assert!(matches!(
        concurrent.abandon_approval(thread.id, review.id).await,
        Err(ConversationError::Busy)
    ));
    proceed.notify_one();
    let ready = decision.await.unwrap();
    assert_eq!(ready.phase, ApprovalPhase::Ready);
    assert_eq!(ready.decision, Some(ApprovalDecision::Approve));

    let note = sqlx::query_as::<_, (String, String, String, String)>(
        "SELECT approval, tenant, owner, title FROM fixture_notes",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        note,
        [(
            review.id.to_string(),
            "west".into(),
            "alice".into(),
            "Zürich's meeting".into()
        )]
    );
    fixture.assert_no_request().await;

    let (result, resumed_payload) = tokio::join!(alice.resume_tool(thread.id, review.id), async {
        let captured = fixture.next().await;
        let resumed_payload = captured.payload.clone();
        captured.respond(
            "503 Service Unavailable",
            "",
            json!({"error":"fixture outage"}),
        );
        resumed_payload
    });
    assert!(matches!(
        result,
        Err(ConversationError::Provider(AiError::Api {
            status: 503,
            ..
        }))
    ));
    assert_eq!(resumed_payload["tools"], initial["tools"]);
    assert_eq!(resumed_payload["tool_choice"], json!({"type":"none"}));
    assert_eq!(
        resumed_payload["messages"][1]["content"],
        requested_note("Zürich's meeting")
    );
    assert_eq!(
        resumed_payload["messages"][2]["content"],
        json!([{
            "type":"tool_result", "tool_use_id":"toolu_reviewed",
            "content":"note stored", "is_error":false,
        }])
    );
    drop(approvals);
    drop(other);

    let restarted = worker(&fixture, &database, "sales")
        .await
        .system("changed system");
    let alice = restarted.for_tenant("west", "alice").unwrap();
    let (result, repeated_payload) = tokio::join!(
        alice.resume_tool(thread.id, review.id),
        fixture.reply("The note was saved.")
    );
    let turn = result.unwrap();
    assert_eq!(resumed_payload, repeated_payload);
    assert_eq!(turn.revision, 1);
    assert_eq!(alice.history(thread.id, 0).await.unwrap(), [turn]);
    assert_eq!(
        alice.approval(thread.id, review.id).await.unwrap().phase,
        ApprovalPhase::Completed
    );
    assert!(alice.pending_approval(thread.id).await.unwrap().is_none());
    assert!(matches!(
        alice.resume_tool(thread.id, review.id).await,
        Err(ConversationError::ApprovalAlreadyDecided)
    ));
    assert!(matches!(
        alice
            .decide_tool(thread.id, review.id, ApprovalDecision::Approve)
            .await,
        Err(ConversationError::ApprovalAlreadyDecided)
    ));
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM fixture_notes")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 1);
    fixture.assert_no_request().await;
}

#[tokio::test]
async fn denial_never_runs_a_tool_and_unknown_or_unreviewable_requests_fail_closed() {
    let mut fixture = Fixture::start().await;
    let database = DatabaseFile::new();
    let original = worker(&fixture, &database, "sales")
        .await
        .approval_tool(note_tool(), "original", |_| async {
            panic!("denied tool cannot run")
        })
        .unwrap();
    let user = original.for_tenant("west", "alice").unwrap();
    let thread = user.start().await.unwrap();
    let (paused, ()) = tokio::join!(user.request_turn(thread.id, 0, "try saving"), async {
        fixture.next().await.tool_response(requested_note("denied"))
    });
    let ReviewedTurn::AwaitingApproval(review) = paused.unwrap() else {
        panic!("expected a review");
    };

    let replacement = worker(&fixture, &database, "sales")
        .await
        .approval_tool(note_tool(), "changed", |_| async {
            panic!("new version cannot run")
        })
        .unwrap();
    let user = replacement.for_tenant("west", "alice").unwrap();
    let other_namespace = worker(&fixture, &database, "support").await;
    assert!(matches!(
        other_namespace
            .for_tenant("west", "alice")
            .unwrap()
            .approval(thread.id, review.id)
            .await,
        Err(ConversationError::NotFound)
    ));
    assert!(matches!(
        user.resume_tool(thread.id, review.id).await,
        Err(ConversationError::ApprovalNotReady)
    ));
    assert!(matches!(
        user.decide_tool(thread.id, review.id, ApprovalDecision::Approve)
            .await,
        Err(ConversationError::ToolUnavailable)
    ));
    let denied = user
        .decide_tool(thread.id, review.id, ApprovalDecision::Reject)
        .await
        .unwrap();
    assert_eq!(denied.decision, Some(ApprovalDecision::Reject));
    assert_eq!(denied.phase, ApprovalPhase::Ready);
    assert!(matches!(
        user.decide_tool(thread.id, review.id, ApprovalDecision::Approve)
            .await,
        Err(ConversationError::ApprovalAlreadyDecided)
    ));
    let (result, payload) = tokio::join!(
        user.resume_tool(thread.id, review.id),
        fixture.reply("The note was not saved.")
    );
    assert_eq!(result.unwrap().revision, 1);
    assert_eq!(payload["messages"][2]["content"][0]["is_error"], true);
    assert_eq!(
        payload["messages"][2]["content"][0]["content"],
        "The user rejected this tool call."
    );

    let mut parallel = requested_note("first");
    parallel
        .as_array_mut()
        .unwrap()
        .push(requested_note("second")[0].clone());
    let mut unknown_tool = requested_note("title");
    unknown_tool[0]["name"] = json!("unknown");
    for response in [
        parallel,
        unknown_tool,
        requested_note(&"x".repeat(17 * 1024)),
    ] {
        let (invalid, ()) = tokio::join!(user.request_turn(thread.id, 1, "try again"), async {
            fixture.next().await.tool_response(response)
        });
        assert!(matches!(
            invalid,
            Err(ConversationError::InvalidResponse | ConversationError::ToolUnavailable)
        ));
        assert!(user.pending_approval(thread.id).await.unwrap().is_none());
        assert_eq!(user.thread(thread.id).await.unwrap().revision, 1);
    }
}

#[tokio::test]
async fn old_sqlite_threads_survive_schema_upgrade_without_becoming_tenant_threads() {
    let mut fixture = Fixture::start().await;
    let database = DatabaseFile::new();
    let pool = open_fixture_pool(&database).await;
    let legacy_thread = Uuid::new_v4();
    sqlx::query("CREATE TABLE rf_ai_threads (id TEXT PRIMARY KEY NOT NULL, namespace TEXT NOT NULL,
                 owner TEXT NOT NULL, revision INTEGER NOT NULL DEFAULT 0, lease_token TEXT, lease_until INTEGER)")
        .execute(&pool).await.unwrap();
    sqlx::query(
        "INSERT INTO rf_ai_threads (id, namespace, owner) VALUES (?, 'sales', 'west:alice')",
    )
    .bind(legacy_thread.to_string())
    .execute(&pool)
    .await
    .unwrap();
    let mode: String = sqlx::query_scalar("PRAGMA journal_mode")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(mode, "delete");

    // A reader on the legacy database prevents the exclusive lock required
    // for switching to WAL. Both workers must wait until it releases the lock.
    let mut reader = pool.begin().await.unwrap();
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM rf_ai_threads")
        .fetch_one(&mut *reader)
        .await
        .unwrap();
    assert_eq!(count, 1);
    let open_workers = async {
        tokio::join!(
            worker(&fixture, &database, "sales"),
            worker(&fixture, &database, "sales")
        )
    };
    let (first, second) = {
        tokio::pin!(open_workers);
        tokio::select! {
            _ = &mut open_workers => panic!("workers opened before the legacy reader released its lock"),
            _ = tokio::time::sleep(Duration::from_millis(150)) => {}
        }
        reader.commit().await.unwrap();
        timeout(WAIT, open_workers).await.unwrap()
    };
    pool.close().await;
    let reopened_pool = open_fixture_pool(&database).await;
    let mode: String = sqlx::query_scalar("PRAGMA journal_mode")
        .fetch_one(&reopened_pool)
        .await
        .unwrap();
    assert_eq!(mode, "wal");

    let existing = first.for_user("west:alice").unwrap();
    let scoped = first.for_tenant("west", "alice").unwrap();
    assert!(matches!(
        scoped.thread(legacy_thread).await,
        Err(ConversationError::NotFound)
    ));
    assert_eq!(existing.thread(legacy_thread).await.unwrap().revision, 0);
    let (result, _) = tokio::join!(
        existing.send(legacy_thread, "legacy thread still works"),
        fixture.reply("it still works")
    );
    assert_eq!(result.unwrap().revision, 1);
    let fresh = scoped.start().await.unwrap();
    assert_eq!(
        second
            .for_tenant("west", "alice")
            .unwrap()
            .thread(fresh.id)
            .await
            .unwrap(),
        fresh
    );
    assert!(matches!(
        existing.thread(fresh.id).await,
        Err(ConversationError::NotFound)
    ));
}

#[tokio::test]
async fn interrupted_execution_is_never_reclaimed_and_can_be_abandoned_after_its_deadline() {
    let mut fixture = Fixture::start().await;
    let database = DatabaseFile::new();
    let entered = Arc::new(Notify::new());
    let first = worker(&fixture, &database, "sales")
        .await
        .approval_tool(note_tool(), "v1", {
            let entered = entered.clone();
            move |_| {
                let entered = entered.clone();
                async move {
                    entered.notify_one();
                    std::future::pending().await
                }
            }
        })
        .unwrap();
    let owner = first.for_tenant("west", "alice").unwrap();
    let thread = owner.start().await.unwrap();
    let (paused, ()) = tokio::join!(owner.request_turn(thread.id, 0, "save note"), async {
        fixture
            .next()
            .await
            .tool_response(requested_note("interrupted"))
    });
    let ReviewedTurn::AwaitingApproval(review) = paused.unwrap() else {
        panic!("expected a review");
    };
    let mut abandoned_worker =
        Box::pin(owner.decide_tool(thread.id, review.id, ApprovalDecision::Approve));
    tokio::select! {
        result = &mut abandoned_worker => panic!("unexpected tool result: {result:?}"),
        result = timeout(WAIT, entered.notified()) => result.unwrap(),
    }
    drop(abandoned_worker);
    drop(first);

    let replacement = worker(&fixture, &database, "sales")
        .await
        .approval_tool(note_tool(), "v1", |_| async {
            panic!("worker replayed interrupted tool")
        })
        .unwrap();
    let owner = replacement.for_tenant("west", "alice").unwrap();
    assert_eq!(
        owner
            .pending_approval(thread.id)
            .await
            .unwrap()
            .unwrap()
            .phase,
        ApprovalPhase::Executing
    );
    assert!(matches!(
        owner.abandon_approval(thread.id, review.id).await,
        Err(ConversationError::Busy)
    ));
    let pool = open_fixture_pool(&database).await;
    sqlx::query("UPDATE rf_ai_tool_approvals SET claim_until = unixepoch() - 1 WHERE id = ?")
        .bind(review.id.to_string())
        .execute(&pool)
        .await
        .unwrap();
    assert!(matches!(
        owner
            .decide_tool(thread.id, review.id, ApprovalDecision::Approve)
            .await,
        Err(ConversationError::ApprovalAlreadyDecided)
    ));
    owner.abandon_approval(thread.id, review.id).await.unwrap();
    assert!(owner.pending_approval(thread.id).await.unwrap().is_none());
    let final_review = owner.approval(thread.id, review.id).await.unwrap();
    assert_eq!(final_review.phase, ApprovalPhase::Abandoned);
    assert_eq!(final_review.decision, Some(ApprovalDecision::Approve));
    assert!(matches!(
        owner
            .decide_tool(thread.id, review.id, ApprovalDecision::Approve)
            .await,
        Err(ConversationError::ApprovalAlreadyDecided)
    ));

    let (new_turn, payload) = tokio::join!(
        owner.send_if_revision(thread.id, 0, "do something else"),
        fixture.reply("Okay.")
    );
    assert_eq!(new_turn.unwrap().revision, 1);
    assert_eq!(payload["messages"].as_array().unwrap().len(), 1);
}
