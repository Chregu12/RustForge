#[allow(dead_code)]
mod support;

use axum::{
    body::{Body, Bytes},
    http::{header, StatusCode},
    response::IntoResponse,
    Json,
};
use futures::{stream, TryStreamExt};
use rf_ai::{
    AiError, AnthropicProvider, ChatProvider, ChatRequest, EmbeddingProvider, Fallback,
    GeminiProvider, ImageEditProvider, ImageEditRequest, ImageRequest, Media, Message,
    OpenAiProvider, StreamingProvider,
};
use serde_json::json;
use std::sync::Arc;
use support::HttpFixture;

fn sse(chunks: &[&'static str]) -> axum::response::Response {
    let chunks: Vec<_> = chunks
        .iter()
        .map(|chunk| Ok::<_, std::io::Error>(Bytes::from_static(chunk.as_bytes())))
        .collect();
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        Body::from_stream(stream::iter(chunks)),
    )
        .into_response()
}

#[tokio::test]
async fn native_streams_parse_split_frames_and_enforce_terminal_events() {
    let mut fixture = HttpFixture::start([
        sse(&["data: {\"choices\":[{\"delta\":{\"content\":\"hel","lo\"}}]}\r\n\r\n", "data: [DONE]\r\n\r\n"]),
        sse(&[":heartbeat\n\n", "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"text\":\"world\"}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"]),
        sse(&["data: {\"candidates\":[{\"finishReason\":\"STOP\",\"content\":{\"parts\":[{\"text\":\"final\"}]}}]}\n\n"]),
        sse(&["data: {\"choices\":[{\"delta\":{\"content\":\"unfinished\"}}]}\n\n"]),
    ]).await;
    let base = &fixture.server.url;
    let openai = OpenAiProvider::new("oai-fixture").with_base_url(base);
    let anthropic = AnthropicProvider::new("claude-fixture").with_base_url(base);
    let gemini = GeminiProvider::new("gemini-fixture", "embedding").with_base_url(base);
    let request = ChatRequest::new("fixture").message(Message::user("hello"));
    for (provider, expected) in [
        (&openai as &dyn StreamingProvider, "hello"),
        (&anthropic as &dyn StreamingProvider, "world"),
        (&gemini as &dyn StreamingProvider, "final"),
    ] {
        let words: Vec<String> = provider
            .stream_text(&request)
            .await
            .unwrap()
            .try_collect()
            .await
            .unwrap();
        assert_eq!(words.concat(), expected);
    }
    assert!(matches!(
        openai
            .stream_text(&request)
            .await
            .unwrap()
            .try_collect::<Vec<_>>()
            .await,
        Err(AiError::Http(_))
    ));
    let first = fixture.request("/chat/completions");
    assert_eq!(first.json()["stream"], true);
    let second = fixture.request("/v1/messages");
    assert_eq!(second.headers["x-api-key"], "claude-fixture");
    assert_eq!(second.json()["stream"], true);
    let third = fixture.request("/models/fixture:streamGenerateContent");
    assert_eq!(third.headers["x-goog-api-key"], "gemini-fixture");
    fixture.request("/chat/completions");
    fixture.finished();
}

#[tokio::test]
async fn provider_fallback_translates_model_and_gemini_embeds_in_order() {
    let mut fixture = HttpFixture::start([
        (StatusCode::TOO_MANY_REQUESTS, "test throttle").into_response(),
        Json(
            json!({"responseId":"gemini-fixture","candidates":[{"finishReason":"STOP","content":{
            "parts":[{"thought":true,"text":"hidden"},{"text":"answer"}]
        }}],"usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":2}}),
        )
        .into_response(),
        Json(json!({"embeddings":[{"values":[1,0]},{"values":[0,1]}]})).into_response(),
        (StatusCode::UNAUTHORIZED, "test authorization failure").into_response(),
    ])
    .await;
    let openai = OpenAiProvider::new("openai-fixture").with_base_url(&fixture.server.url);
    let gemini =
        GeminiProvider::new("gemini-fixture", "vector-fixture").with_base_url(&fixture.server.url);
    let provider = Fallback::<dyn ChatProvider>::new(Arc::new(openai))
        .then(Arc::new(gemini.clone()), "gemini-chat");
    let request = ChatRequest::new("openai-chat")
        .system("Be brief")
        .message(Message::user("question"));
    let answer = provider.chat(&request).await.unwrap();
    assert_eq!(answer.text(), "answer");
    assert_eq!(answer.usage.input_tokens, 5);
    fixture.request("/chat/completions");
    let request_body = fixture
        .request("/models/gemini-chat:generateContent")
        .json();
    assert_eq!(
        request_body["systemInstruction"]["parts"][0]["text"],
        "Be brief"
    );
    assert_eq!(
        gemini
            .embed(&["left".into(), "right".into()])
            .await
            .unwrap(),
        [vec![1.0, 0.0], vec![0.0, 1.0]]
    );
    assert_eq!(
        fixture
            .request("/models/vector-fixture:batchEmbedContents")
            .json()["requests"][1]["content"]["parts"][0]["text"],
        "right"
    );
    assert!(matches!(
        provider.chat(&request).await,
        Err(AiError::Api { status: 401, .. })
    ));
    fixture.request("/chat/completions");
    fixture.finished();
}

#[tokio::test]
async fn native_image_edit_uploads_multiple_images_and_mask() {
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVQIHWP4z8DwHwAFgAI/ScLbtAAAAABJRU5ErkJggg==";
    use base64::{engine::general_purpose::STANDARD, Engine};
    let bytes = STANDARD.decode(png).unwrap();
    let source = Media {
        mime_type: "image/png".into(),
        bytes: bytes.clone(),
    };
    let mut fixture =
        HttpFixture::start([Json(json!({"data":[{"b64_json":png}]})).into_response()]).await;
    let openai = OpenAiProvider::new("").with_base_url(&fixture.server.url);
    let request = ImageEditRequest {
        image: ImageRequest::new("fixture-image", "Adjust the background"),
        sources: vec![source.clone(), source.clone()],
        mask: Some(source),
    };
    assert_eq!(openai.edit_images(&request).await.unwrap()[0].bytes, bytes);
    let body = fixture.request("/images/edits").bytes;
    let body = String::from_utf8_lossy(&body);
    for field in [
        "name=\"image[]\"; filename=\"source-0.png\"",
        "name=\"image[]\"; filename=\"source-1.png\"",
        "name=\"mask\"; filename=\"mask.png\"",
        "Adjust the background",
    ] {
        assert!(body.contains(field), "{body:?}");
    }
}

#[tokio::test]
async fn elevenlabs_speech_and_transcription_and_cohere_reranking_use_native_formats() {
    use rf_ai::{
        CohereRerankProvider, ElevenLabsProvider, RerankDocument, Reranker, SpeechProvider,
        SpeechRequest, TranscriptionProvider, TranscriptionRequest,
    };
    let speech: &[u8] = b"ID3\0fixture";
    let mut fixture = HttpFixture::start([
        ([(header::CONTENT_TYPE, "audio/mpeg")], speech).into_response(),
        Json(json!({"text":"Fixture words","language_code":"en"})).into_response(),
        Json(json!({"results":[{"index":1,"relevance_score":0.91}]})).into_response(),
    ])
    .await;
    let provider = ElevenLabsProvider::new("eleven-fixture").with_base_url(&fixture.server.url);
    let audio = provider
        .synthesize(&SpeechRequest::new(
            "test-model",
            "Fixture words",
            "voice_test",
        ))
        .await
        .unwrap();
    assert_eq!(audio.bytes, speech);
    let request = fixture.request("/text-to-speech/voice_test");
    assert_eq!(request.headers["xi-api-key"], "eleven-fixture");
    assert_eq!(request.json()["model_id"], "test-model");
    let mut transcription = TranscriptionRequest::new("stt-fixture", "test.mp3", audio);
    transcription.language = Some("en".into());
    assert_eq!(
        provider.transcribe(&transcription).await.unwrap().text,
        "Fixture words"
    );
    let upload = fixture.request("/speech-to-text").bytes;
    let form = String::from_utf8_lossy(&upload);
    assert!(form.contains("name=\"model_id\"") && form.contains("name=\"language_code\""));

    let ranker = Reranker::new(
        CohereRerankProvider::new("cohere-fixture", "fixture-rank")
            .unwrap()
            .with_base_url(&fixture.server.url),
    );
    let documents = [
        RerankDocument {
            id: 10,
            text: "Unrelated".into(),
            metadata: "hidden-a",
        },
        RerankDocument {
            id: 20,
            text: "Fixture matches".into(),
            metadata: "hidden-b",
        },
    ];
    let results = ranker.rerank("matches", &documents, 1).await.unwrap();
    assert_eq!(results[0].document.id, 20);
    let request = fixture.request("/rerank");
    assert_eq!(request.headers["authorization"], "Bearer cohere-fixture");
    assert_eq!(
        request.json(),
        json!({"query":"matches","model":"fixture-rank",
        "top_n":1,"documents":["Unrelated","Fixture matches"]})
    );
    fixture.finished();
}

#[tokio::test]
async fn gemini_agent_round_trips_native_tool_state_without_exposing_it_as_a_transcript_id() {
    use rf_ai::{Agent, Tool};
    let continuity = "fixture-opaque-context-neutral";
    let mut fixture = HttpFixture::start([
        Json(json!({"candidates":[{"content":{"parts":[{
            "functionCall":{"id":"call-provider-1","name":"add","args":{"left":2,"right":3}},
            "thoughtSignature":continuity,
        }]}}]}))
        .into_response(),
        Json(json!({"candidates":[{"finishReason":"STOP","content":{"parts":[{"text":"5"}]}}]}))
            .into_response(),
    ])
    .await;
    let provider =
        GeminiProvider::new("local-gemini", "vectors").with_base_url(&fixture.server.url);
    let agent = Agent::new(provider).tool(
        Tool::new("add", "Add numbers", json!({"type":"object"})),
        |args| Ok((args["left"].as_i64().unwrap() + args["right"].as_i64().unwrap()).to_string()),
    );
    let result = agent
        .execute(&ChatRequest::new("fixture").message(Message::user("Add 2 and 3")))
        .await
        .unwrap();
    assert_eq!(result.response.text(), "5");
    assert_eq!(result.messages.len(), 4);
    assert!(!serde_json::to_string(&result.messages)
        .unwrap()
        .contains(continuity));
    let first = fixture.request("/models/fixture:generateContent").json();
    assert_eq!(first["tools"][0]["functionDeclarations"][0]["name"], "add");
    let second = fixture.request("/models/fixture:generateContent").json();
    assert_eq!(
        second["contents"][1]["parts"][0]["thoughtSignature"],
        continuity
    );
    assert_eq!(
        second["contents"][2]["parts"][0]["functionResponse"]["id"],
        "call-provider-1"
    );
    assert_eq!(
        second["contents"][2]["parts"][0]["functionResponse"]["response"]["output"],
        "5"
    );
}

#[tokio::test]
async fn streamed_tool_error_continues_over_http_and_saves_the_final_turn() {
    use rf_ai::{Agent, AgentEvent, ConversationStore, Conversations, Tool};

    let mut fixture = HttpFixture::start([
        sse(&[
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call-1\",\"function\":{\"name\":\"lookup\",\"arguments\":\"{\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n",
        ]),
        sse(&[
            "data: {\"choices\":[{\"delta\":{\"content\":\"Try \"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"again\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        ]),
        Json(json!({
            "id":"after-restart","model":"fixture",
            "choices":[{"finish_reason":"stop","message":{"content":"I remember the lookup."}}]
        })).into_response(),
    ]).await;
    let provider = OpenAiProvider::new("").with_base_url(&fixture.server.url);
    let agent = Agent::new(provider).tool(
        Tool::new("lookup", "Lookup", json!({"type":"object"})),
        |_| Err(AiError::Http("private-backend-message".into())),
    );
    let database =
        std::env::temp_dir().join(format!("rf-ai-stream-{}.sqlite", uuid::Uuid::new_v4()));
    let store = ConversationStore::open(&database).await.unwrap();
    let conversations = Conversations::new(agent, store, "stream-fixture")
        .unwrap()
        .retain_tool_context(true);
    let user = conversations.for_user("test-user").unwrap();
    let id = user.start().await.unwrap().id;
    let mut events = Vec::new();
    user.send_with_events(id, 0, "Look this up", |event| {
        events.push(event);
        std::future::ready(Ok(()))
    })
    .await
    .unwrap();
    assert!(matches!(events.as_slice(), [
        AgentEvent::ToolStarted { .. }, AgentEvent::ToolFinished { failed: true, .. },
        AgentEvent::Text { delta: first }, AgentEvent::Text { delta: second },
    ] if first == "Try " && second == "again"));
    assert_eq!(fixture.request("/chat/completions").json()["stream"], true);
    let second = fixture.request("/chat/completions").json();
    assert!(second.to_string().contains("could not complete"));
    assert!(!second.to_string().contains("private-backend-message"));
    assert!(matches!(
        user.send_with_events(id, 0, "Look this up", |_| std::future::ready(Ok(())))
            .await,
        Err(rf_ai::ConversationError::StaleTurn)
    ));
    drop(conversations);
    let reopened = Conversations::new(
        OpenAiProvider::new("").with_base_url(&fixture.server.url),
        ConversationStore::open(&database).await.unwrap(),
        "stream-fixture",
    )
    .unwrap()
    .retain_tool_context(true);
    let user = reopened.for_user("test-user").unwrap();
    let history = user.history(id, 0).await.unwrap();
    assert_eq!(history[0].response.text(), "Try again");
    assert_eq!(
        user.send_if_revision(id, 1, "Do you recall?")
            .await
            .unwrap()
            .response
            .text(),
        "I remember the lookup."
    );
    let continued = fixture.request("/chat/completions").json();
    assert!(continued.to_string().contains("could not complete"));
    assert_eq!(continued["messages"][2]["tool_call_id"], "call-1");
    fixture.finished();
    drop(reopened);
    let _ = std::fs::remove_file(database);
}

#[tokio::test]
async fn knowledge_tool_searches_restart_persistent_scoped_documents() {
    use rf_ai::{knowledge::KnowledgeStore, Agent};

    let database =
        std::env::temp_dir().join(format!("rf-ai-library-{}.sqlite", uuid::Uuid::new_v4()));
    let store = KnowledgeStore::open(&database).await.unwrap();
    let first = store.scoped("acme").unwrap();
    let second = store.scoped("other").unwrap();
    first
        .put(
            "shared-id",
            "Packing handbook",
            "Borealis shipping policy for local returns.",
        )
        .await
        .unwrap();
    second
        .put(
            "shared-id",
            "Private handbook",
            "Borealis private-account-record",
        )
        .await
        .unwrap();
    drop((store, first, second));

    let mut fixture = HttpFixture::start([
        Json(json!({
            "id":"tool-turn","model":"fixture","choices":[{"finish_reason":"tool_calls","message":{"tool_calls":[{
                "id":"call-search","function":{"name":"search_knowledge","arguments":"{\"query\":\"Borealis\"}"}
            }]}}]
        })).into_response(),
        Json(json!({
            "id":"answer","model":"fixture","choices":[{"finish_reason":"stop","message":{"content":"See the handbook."}}]
        })).into_response(),
    ]).await;
    let reopened = KnowledgeStore::open(&database).await.unwrap();
    let scope = reopened.scoped("acme").unwrap();
    let provider = OpenAiProvider::new("").with_base_url(&fixture.server.url);
    let agent = scope.clone().register(Agent::new(provider));
    assert_eq!(
        agent.run("Find the returns policy.").await.unwrap(),
        "See the handbook."
    );
    let first_request = fixture.request("/chat/completions").json();
    assert_eq!(
        first_request["tools"][0]["function"]["name"],
        "search_knowledge"
    );
    let continued = fixture.request("/chat/completions").json().to_string();
    assert!(continued.contains("Borealis shipping policy"));
    assert!(!continued.contains("private-account-record"));
    fixture.finished();
    scope
        .put(
            "shared-id",
            "Updated handbook",
            "Replacement packing notes.",
        )
        .await
        .unwrap();
    assert!(scope.search("Borealis", 3).await.unwrap().is_empty());
    assert_eq!(scope.search("Replacement", 3).await.unwrap().len(), 1);
    assert!(scope.remove("shared-id").await.unwrap());
    assert!(scope.search("Replacement", 3).await.unwrap().is_empty());
    drop((agent, scope, reopened));
    let _ = std::fs::remove_file(database);
}

#[tokio::test]
async fn converse_stream_authenticates_then_delivers_progress_and_commit_over_http() {
    use rf_ai::{
        converse::{Principal, WebChat},
        Agent, ConversationStore, ConversationTurn, Conversations, Thread,
    };
    use support::{Scratch, Server};

    let mut fixture = HttpFixture::start([sse(&[
        "data: {\"choices\":[{\"delta\":{\"content\":\"Live \"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"answer\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    ])])
    .await;
    let scratch = Scratch::new();
    let start = || async {
        let provider = OpenAiProvider::new("").with_base_url(&fixture.server.url);
        let conversations = Conversations::new(
            Agent::new(provider),
            ConversationStore::open(scratch.path.join("converse.sqlite"))
                .await
                .unwrap(),
            "ops",
        )
        .unwrap();
        let web = WebChat::new(
            |headers| match headers.get("authorization")?.to_str().ok()? {
                "Bearer alice" => Some(Principal::new("tenant", "alice")),
                "Bearer bob" => Some(Principal::new("tenant", "bob")),
                _ => None,
            },
        );
        Server::start(web.streaming_router(conversations)).await
    };
    let server = start().await;
    let client = reqwest::Client::new();
    let thread: Thread = client
        .post(format!("{}/threads", server.url))
        .bearer_auth("alice")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let url = format!("{}/threads/{}", server.url, thread.id);
    let post = |user: &str| {
        client
            .post(format!("{url}/stream"))
            .bearer_auth(user)
            .json(&json!({"prompt":"Live answer?","revision":0}))
    };
    assert_eq!(
        post("nobody").send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post("bob").send().await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    let response = post("alice")
        .header("idempotency-key", "request-42")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "text/event-stream"
    );
    let events = response.text().await.unwrap();
    assert!(events.contains("event: progress\ndata: {\"type\":\"text\",\"delta\":\"Live \"}"));
    assert!(
        events.contains("event: commit")
            && events.contains("data: {\"revision\":1}")
            && events.contains("id: 1")
    );
    assert_eq!(
        post("alice").send().await.unwrap().status(),
        StatusCode::CONFLICT
    );
    let history: Vec<ConversationTurn> = client
        .get(format!("{url}/turns"))
        .bearer_auth("alice")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(history[0].response.text(), "Live answer");
    server.stop().await;
    let restarted = start().await;
    let replay_url = format!("{}/threads/{}/events", restarted.url, thread.id);
    assert_eq!(
        client
            .get(&replay_url)
            .bearer_auth("bob")
            .header("Last-Event-ID", "0")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    let replayed = client
        .get(&replay_url)
        .bearer_auth("alice")
        .header("Last-Event-ID", "0")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(replayed.contains("id: 1"));
    assert!(replayed.contains("Live answer"));
    let exhausted = client
        .get(&replay_url)
        .bearer_auth("alice")
        .header("Last-Event-ID", "1")
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(exhausted.is_empty());
    let retry = |prompt: &str| {
        client
            .post(format!("{}/threads/{}/stream", restarted.url, thread.id))
            .bearer_auth("alice")
            .header("idempotency-key", "request-42")
            .json(&json!({"prompt":prompt,"revision":0}))
    };
    let replay = retry("Live answer?")
        .send()
        .await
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
    let conflict = retry("Changed prompt")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(conflict.contains("event: error\ndata: {\"code\":\"conflict\"}"));
    fixture.request("/chat/completions");
    fixture.finished();
    restarted.stop().await;
}

#[tokio::test]
async fn anthropic_stream_assembles_tool_arguments_and_reports_usage_over_http() {
    use rf_ai::{Agent, AgentEvent, Tool};

    let mut fixture = HttpFixture::start([
        sse(&[
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"first\",\"model\":\"fixture\",\"usage\":{\"input_tokens\":3}}}\n\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"search-1\",\"name\":\"query\",\"input\":{}}}\n\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"q\\\":\"}}\n\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"book\\\"}\"}}\n\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":4}}\n\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        ]),
        sse(&[
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"second\",\"model\":\"fixture\",\"usage\":{\"input_tokens\":5}}}\n\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Found it.\"}}\n\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        ]),
    ]).await;
    let provider = Arc::new(AnthropicProvider::new("fixture").with_base_url(&fixture.server.url));
    let agent = Agent::new(provider).tool(
        Tool::new("query", "Query", json!({"type":"object"})),
        |input| {
            assert_eq!(input["q"], "book");
            Ok("Found a book".into())
        },
    );
    let mut events = Vec::new();
    let response = agent
        .execute_with_events(
            &ChatRequest::new("fixture").message(Message::user("Find a title.")),
            |event| {
                events.push(event);
                std::future::ready(Ok(()))
            },
        )
        .await
        .unwrap()
        .response;
    assert_eq!(response.text(), "Found it.");
    assert_eq!(response.usage.input_tokens, 8);
    assert_eq!(response.usage.output_tokens, 6);
    assert!(matches!(events.as_slice(), [
        AgentEvent::ToolStarted { .. }, AgentEvent::ToolFinished { failed:false, .. },
        AgentEvent::Text { delta }
    ] if delta == "Found it."));
    assert_eq!(fixture.request("/v1/messages").json()["stream"], true);
    assert!(fixture
        .request("/v1/messages")
        .json()
        .to_string()
        .contains("Found a book"));
    fixture.finished();
}

#[tokio::test]
async fn hosted_vector_store_and_file_search_round_trip_over_provider_http() {
    use axum::http::Method;

    let mut fixture = HttpFixture::start([
        Json(json!({"id":"vs_fixture"})).into_response(),
        Json(json!({"id":"file-fixture"})).into_response(),
        Json(json!({"id":"file-fixture","status":"in_progress"})).into_response(),
        Json(json!({"id":"file-fixture","status":"completed"})).into_response(),
        Json(json!({"data":[{"file_id":"file-fixture","filename":"policy.txt","score":0.95,
            "content":[{"type":"text","text":"Return within 14 days."}]}]})).into_response(),
        Json(json!({"status":"completed","output":[{"type":"file_search_call"},
            {"type":"message","role":"assistant","content":[{"type":"output_text","text":"14 days.",
            "annotations":[{"type":"file_citation","file_id":"file-fixture","filename":"policy.txt","index":0}]}]}]
        })).into_response(),
        Json(json!({"deleted":true})).into_response(),
        Json(json!({"deleted":true})).into_response(),
        Json(json!({"deleted":true})).into_response(),
    ]).await;
    let provider = OpenAiProvider::new("fixture-file-key").with_base_url(&fixture.server.url);
    assert!(provider.vector_store("../../files").is_err());
    let store = provider
        .create_vector_store("fixture policy")
        .await
        .unwrap();
    let file = provider
        .upload_vector_file("policy.txt", b"Return within 14 days.".to_vec())
        .await
        .unwrap();
    let attributes = json!({"category":"policy","active":true})
        .as_object()
        .unwrap()
        .clone();
    assert_eq!(
        store
            .attach(&file, attributes.clone())
            .await
            .unwrap()
            .status,
        "in_progress"
    );
    let reopened = provider.vector_store(store.id()).unwrap();
    assert_eq!(reopened.file(&file).await.unwrap().status, "completed");
    let hits = reopened
        .search_filtered("refund", 3, &attributes)
        .await
        .unwrap();
    assert_eq!(hits[0].content[0].text, "Return within 14 days.");
    let answer = reopened
        .answer_filtered("fixture-model", "When can I return this?", 3, &attributes)
        .await
        .unwrap();
    assert_eq!(answer.text, "14 days.");
    assert_eq!(answer.citations[0].file_id, file);
    reopened.detach(&file).await.unwrap();
    reopened.delete().await.unwrap();
    provider.delete_vector_file(&file).await.unwrap();

    assert_eq!(
        fixture.request("/vector_stores").json()["name"],
        "fixture policy"
    );
    let upload = fixture.request("/files");
    assert!(upload.headers[header::CONTENT_TYPE]
        .to_str()
        .unwrap()
        .starts_with("multipart/form-data;"));
    assert!(String::from_utf8_lossy(&upload.bytes).contains("Return within 14 days."));
    assert_eq!(
        fixture.request("/vector_stores/vs_fixture/files").json()["file_id"],
        file
    );
    assert_eq!(
        fixture
            .request("/vector_stores/vs_fixture/files/file-fixture")
            .method,
        Method::GET
    );
    assert_eq!(
        fixture.request("/vector_stores/vs_fixture/search").json()["filters"]["type"],
        "and"
    );
    let answer_request = fixture.request("/responses").json();
    assert_eq!(answer_request["store"], false);
    assert_eq!(
        answer_request["tools"][0]["vector_store_ids"][0],
        "vs_fixture"
    );
    assert_eq!(
        answer_request["tools"][0]["filters"]["filters"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        fixture
            .request("/vector_stores/vs_fixture/files/file-fixture")
            .method,
        Method::DELETE
    );
    assert_eq!(
        fixture.request("/vector_stores/vs_fixture").method,
        Method::DELETE
    );
    assert_eq!(
        fixture.request("/files/file-fixture").method,
        Method::DELETE
    );
    fixture.finished();
}

#[tokio::test]
async fn gemini_streams_tools_and_retains_the_opaque_signature_on_continuation() {
    use rf_ai::{Agent, AgentEvent, Tool};

    let mut fixture = HttpFixture::start([
        sse(&[
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"Looking. \",\"thoughtSignature\":\"text-opaque\"},{\"thought\":true,\"text\":\"private-thought\"}]}}]}\n\n",
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"lookup\",\"id\":\"call-1\",\"partialArgs\":[{\"jsonPath\":\"$.params[0].q\",\"stringValue\":\"Ru\",\"willContinue\":true}],\"willContinue\":true},\"thoughtSignature\":\"fixture-opaque\"}]}}]}\n\n",
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"id\":\"call-1\",\"partialArgs\":[{\"jsonPath\":\"$.params[0].q\",\"stringValue\":\"st\"}]}}]}}]}\n\n",
            "data: {\"candidates\":[{\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":5,\"candidatesTokenCount\":2}}\n\n",
        ]),
        sse(&[
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"Found it.\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":6,\"candidatesTokenCount\":3}}\n\n",
        ]),
    ]).await;
    let agent = Agent::new(
        GeminiProvider::new("fixture", "embed")
            .with_base_url(&fixture.server.url)
            .with_streamed_tool_arguments(true),
    )
    .tool(
        Tool::new("lookup", "Lookup", json!({"type":"object"})),
        |input| {
            assert_eq!(input["params"][0]["q"], "Rust");
            Ok("Rust result".into())
        },
    );
    let mut events = Vec::new();
    let result = agent
        .execute_with_events(
            &ChatRequest::new("fixture").message(Message::user("Lookup Rust")),
            |event| {
                events.push(event);
                std::future::ready(Ok(()))
            },
        )
        .await
        .unwrap();
    assert_eq!(result.response.text(), "Found it.");
    assert_eq!(result.response.usage.input_tokens, 11);
    assert_eq!(result.response.usage.output_tokens, 5);
    assert!(matches!(events.as_slice(), [
        AgentEvent::Text { delta: start }, AgentEvent::ToolStarted { .. },
        AgentEvent::ToolFinished { failed:false, .. }, AgentEvent::Text { delta: answer }
    ] if start == "Looking. " && answer == "Found it."));
    let first = fixture
        .request("/models/fixture:streamGenerateContent")
        .json();
    assert_eq!(
        first["toolConfig"]["functionCallingConfig"]["streamFunctionCallArguments"],
        true
    );
    let continued = fixture
        .request("/models/fixture:streamGenerateContent")
        .json();
    assert!(continued.to_string().contains("fixture-opaque"));
    assert!(continued.to_string().contains("text-opaque"));
    assert!(continued.to_string().contains("Rust result"));
    assert!(!continued.to_string().contains("private-thought"));
    assert!(!serde_json::to_string(&result.messages)
        .unwrap()
        .contains("fixture-opaque"));
    fixture.finished();
}

#[tokio::test]
#[ignore = "requires a preloaded model served on local Ollama; no model is pulled"]
async fn local_ollama_openai_compatible_provider_streams_a_real_model() {
    use rf_ai::{Agent, AgentEvent};

    let base = std::env::var("RF_AI_TEST_OLLAMA_URL").unwrap();
    let url = reqwest::Url::parse(&base).unwrap();
    assert_eq!(url.scheme(), "http");
    assert!(url.host_str().is_some_and(|name| {
        name.trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
    }));
    assert!(url.username().is_empty() && url.password().is_none());
    let model = std::env::var("RF_AI_TEST_OLLAMA_MODEL").unwrap();
    let provider = OpenAiProvider::new("").with_base_url(base);
    let agent = Agent::new(provider);
    let request = ChatRequest::new(model)
        .max_tokens(128)
        .message(Message::user(
            "Name one primary color in English. Answer in one word.",
        ));
    let mut text = String::new();
    let result = agent
        .execute_with_events(&request, |event| {
            if let AgentEvent::Text { delta } = event {
                text.push_str(&delta);
            }
            std::future::ready(Ok(()))
        })
        .await
        .unwrap();
    assert!(!text.trim().is_empty());
    assert_eq!(text, result.response.text());
}

#[tokio::test]
async fn unfinished_gemini_tool_arguments_never_execute() {
    use rf_ai::{Agent, Tool};

    let mut fixture = HttpFixture::start([sse(&[
        "data: {\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"mutate\",\"willContinue\":true,\"partialArgs\":[{\"jsonPath\":\"$.value\",\"stringValue\":\"unfinished\",\"willContinue\":true}]}}]},\"finishReason\":\"MAX_TOKENS\"}]}\n\n"
    ])]).await;
    let agent = Agent::new(
        GeminiProvider::new("fixture", "embed")
            .with_base_url(&fixture.server.url)
            .with_streamed_tool_arguments(true),
    )
    .tool(
        Tool::new("mutate", "Mutate", json!({"type":"object"})),
        |_| panic!("an unfinished tool call must never execute"),
    );
    let request = ChatRequest::new("fixture").message(Message::user("Change the item."));
    assert!(matches!(
        agent
            .execute_with_events(&request, |_| std::future::ready(Ok(())))
            .await,
        Err(AiError::Serialization(_))
    ));
    fixture.request("/models/fixture:streamGenerateContent");
    fixture.finished();
}

#[tokio::test]
async fn provider_credentials_cannot_use_remote_plaintext() {
    let request = ChatRequest::new("fixture").message(Message::user("hello"));
    for provider in [
        &OpenAiProvider::new("fixture-key").with_base_url("http://remote.invalid")
            as &dyn ChatProvider,
        &AnthropicProvider::new("fixture-key").with_base_url("http://remote.invalid"),
        &GeminiProvider::new("fixture-key", "embed").with_base_url("http://remote.invalid"),
    ] {
        assert!(matches!(
            provider.chat(&request).await,
            Err(AiError::Serialization(_))
        ));
    }
}

#[tokio::test]
async fn streamed_attachment_replay_requires_the_same_attachment_reference() {
    use rf_ai::{
        converse::{Principal, WebChat},
        Agent, Attachment, ConversationStore, Conversations, Thread,
    };
    use support::{Scratch, Server};

    let mut fixture = HttpFixture::start([sse(&[
        "data: {\"choices\":[{\"delta\":{\"content\":\"Attachment response\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    ])]).await;
    let base = fixture.server.url.clone();
    let scratch = Scratch::new();
    let open = || async {
        let provider = OpenAiProvider::new("").with_base_url(&base);
        let conversations = Conversations::new(
            Agent::new(provider),
            ConversationStore::open(scratch.path.join("sse-files.sqlite"))
                .await
                .unwrap(),
            "stream-attachments",
        )
        .unwrap();
        let web = WebChat::bearer_token(
            "fixture-file-bearer".into(),
            Principal::new("tenant", "owner"),
        )
        .unwrap();
        Server::start(web.streaming_router(conversations)).await
    };
    let server = open().await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let token = "fixture-file-bearer";
    let thread: Thread = client
        .post(format!("{}/threads", server.url))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let file: Attachment = client
        .post(format!("{}/threads/{}/attachments", server.url, thread.id))
        .bearer_auth(token)
        .multipart(
            reqwest::multipart::Form::new().part(
                "file",
                reqwest::multipart::Part::text("attachment fixture text")
                    .file_name("fixture.txt")
                    .mime_str("text/plain")
                    .unwrap(),
            ),
        )
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let send = |base: String, files: Vec<uuid::Uuid>| {
        client
            .post(format!("{base}/threads/{}/stream", thread.id))
            .bearer_auth(token)
            .header("idempotency-key", "file-idempotency-key")
            .json(&json!({"revision":0,"prompt":"Read the file","attachments":files}))
    };
    let first = send(server.url.clone(), vec![file.id])
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(first.contains("event: commit"));
    let body = fixture.request("/chat/completions").json();
    assert!(body["messages"][0]["content"]
        .to_string()
        .contains("attachment fixture text"));
    let removed = client
        .delete(format!(
            "{}/threads/{}/attachments/{}",
            server.url, thread.id, file.id
        ))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    assert_eq!(removed.status(), StatusCode::NO_CONTENT);
    drop(server);

    let server = open().await;
    let changed = send(server.url.clone(), vec![])
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(changed.contains("\"code\":\"conflict\""));
    let same = send(server.url.clone(), vec![file.id])
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(same.contains("event: commit"));
    fixture.finished();
}
