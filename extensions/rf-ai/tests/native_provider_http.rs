#[allow(dead_code)]
mod support;

use axum::{
    http::{header, StatusCode},
    response::IntoResponse,
    Json,
};
use rf_ai::prelude::*;
use serde_json::json;

use support::HttpFixture;

const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVQIHWP4z8DwHwAFgAI/ScLbtAAAAABJRU5ErkJggg==";
const WAV: &[u8] = b"RIFF\x26\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x40\x1f\0\0\x80\x3e\0\0\x02\0\x10\0data\x02\0\0\0\0\0";

#[tokio::test]
async fn openai_agent_embeds_calls_tools_and_processes_images_and_audio_over_http() {
    let mut fixture = HttpFixture::start([
        Json(json!({"id":"first","model":"fixture-chat","choices":[{"finish_reason":"tool_calls","message":{
            "content":null,"tool_calls":[{"id":"call_1","type":"function","function":{"name":"add","arguments":"{\"left\":2,\"right\":3}"}}]}}],
            "usage":{"prompt_tokens":6,"completion_tokens":2}})).into_response(),
        Json(json!({"id":"second","model":"fixture-chat","choices":[{"finish_reason":"stop","message":{"content":"5"}}],
            "usage":{"prompt_tokens":9,"completion_tokens":3}})).into_response(),
        Json(json!({"data":[{"index":1,"embedding":[0.0,1.0]},{"index":0,"embedding":[1.0,0.0]}]})).into_response(),
        Json(json!({"data":[{"b64_json":PNG}]})).into_response(),
        ([(header::CONTENT_TYPE, "audio/wav")], WAV).into_response(),
        Json(json!({"text":"a short transcript"})).into_response(),
    ]).await;
    let provider = OpenAiProvider::new("test-provider-token")
        .with_base_url(format!("{}/v1", fixture.server.url))
        .with_embedding_model("fixture-embedding")
        .with_embedding_dimensions(2);
    let agent = Agent::new(provider.clone()).async_tool(
        Tool::new("add", "Add numbers", json!({"type":"object"})),
        |input| async move {
            Ok((input["left"].as_i64().unwrap() + input["right"].as_i64().unwrap()).to_string())
        },
    );
    let request = ChatRequest::new("fixture-chat")
        .system("Test agent")
        .message(Message::with_blocks(
            Role::User,
            vec![
                ContentBlock::image_base64("image/png", PNG),
                ContentBlock::text("Add two and three."),
            ],
        ));
    let answer = agent.respond(&request).await.unwrap();
    assert_eq!(answer.text(), "5");
    assert_eq!(answer.usage.input_tokens, 15);
    assert_eq!(answer.usage.output_tokens, 5);
    let first = fixture.request("/v1/chat/completions");
    assert_eq!(
        first.headers[header::AUTHORIZATION],
        "Bearer test-provider-token"
    );
    assert_eq!(first.json()["messages"][0]["role"], "system");
    assert_eq!(
        first.json()["messages"][1]["content"][0]["image_url"]["url"],
        format!("data:image/png;base64,{PNG}")
    );
    assert_eq!(
        first.json()["tools"][0]["function"]["parameters"]["type"],
        "object"
    );
    let second = fixture.request("/v1/chat/completions").json();
    assert_eq!(second["messages"][2]["tool_calls"][0]["id"], "call_1");
    assert_eq!(
        second["messages"][3],
        json!({"role":"tool","tool_call_id":"call_1","content":"5"})
    );

    assert_eq!(
        provider.embed(&["one".into(), "two".into()]).await.unwrap(),
        [vec![1.0, 0.0], vec![0.0, 1.0]]
    );
    assert_eq!(
        fixture.request("/v1/embeddings").json(),
        json!({
            "model":"fixture-embedding","input":["one","two"],"encoding_format":"float","dimensions":2,
        })
    );

    let images = provider
        .generate_images(&ImageRequest::new("fixture-image", "A blue square"))
        .await
        .unwrap();
    assert_eq!(images[0].mime_type, "image/png");
    assert!(images[0].bytes.starts_with(b"\x89PNG"));
    assert_eq!(
        fixture.request("/v1/images/generations").json()["output_format"],
        "png"
    );

    let mut speech = SpeechRequest::new("fixture-tts", "A short sentence", "alloy");
    speech.response_format = AudioFormat::Wav;
    let audio = provider.synthesize(&speech).await.unwrap();
    assert_eq!(audio.bytes, WAV);
    assert_eq!(audio.mime_type, "audio/wav");
    assert_eq!(
        fixture.request("/v1/audio/speech").json()["response_format"],
        "wav"
    );

    let mut request = TranscriptionRequest::new("fixture-stt", "short.wav", audio);
    request.language = Some("en".into());
    assert_eq!(
        provider.transcribe(&request).await.unwrap().text,
        "a short transcript"
    );
    let request = fixture.request("/v1/audio/transcriptions");
    assert!(request.headers[header::CONTENT_TYPE]
        .to_str()
        .unwrap()
        .starts_with("multipart/form-data; boundary="));
    let body = String::from_utf8_lossy(&request.bytes);
    for expected in [
        "name=\"model\"",
        "fixture-stt",
        "name=\"file\"; filename=\"short.wav\"",
        "audio/wav",
        "RIFF",
        "name=\"language\"",
    ] {
        assert!(body.contains(expected), "{body:?} missing {expected:?}");
    }
    fixture.finished();
}

#[tokio::test]
async fn provider_surfaces_http_errors_and_rejects_malformed_embeddings() {
    let mut fixture = HttpFixture::start([
        (StatusCode::TOO_MANY_REQUESTS, "retry later").into_response(),
        Json(json!({"data":[{"index":0,"embedding":[1.0,1.0]},{"index":0,"embedding":[1.0,1.0]}]}))
            .into_response(),
    ])
    .await;
    let provider = OpenAiProvider::new("").with_base_url(&fixture.server.url);
    assert!(matches!(
        provider
            .generate_images(&ImageRequest::new("image", "test"))
            .await,
        Err(AiError::Api { status: 429, .. })
    ));
    assert!(matches!(
        provider.embed(&["one".into(), "two".into()]).await,
        Err(AiError::Serialization(_))
    ));
    assert!(!fixture
        .request("/images/generations")
        .headers
        .contains_key(header::AUTHORIZATION));
    fixture.request("/embeddings");
    fixture.finished();
}
