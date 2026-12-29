#[allow(dead_code)]
mod support;

use axum::{
    http::{header, StatusCode},
    response::IntoResponse,
    Json,
};
use rf_ai::{
    AiError, AudioFormat, AzureImageProvider, GeminiProvider, ImageEditProvider, ImageEditRequest,
    ImageFormat, ImageProvider, ImageRequest, Media, MistralAudioProvider, OpenRouterMediaProvider,
    SpeechProvider, SpeechRequest, TranscriptionProvider, TranscriptionRequest, XaiImageProvider,
};
use serde_json::{json, Value};
use support::HttpFixture;

fn gemini(parts: Value) -> axum::response::Response {
    Json(json!({"candidates":[{"finishReason":"STOP","content":{"parts":parts}}]})).into_response()
}

fn edit(image: ImageRequest) -> ImageEditRequest {
    ImageEditRequest {
        image,
        sources: vec![Media {
            mime_type: "image/png".into(),
            bytes: vec![1, 2, 3],
        }],
        mask: None,
    }
}

fn recording() -> TranscriptionRequest {
    TranscriptionRequest::new(
        "fixture-transcribe",
        "voice.wav",
        Media {
            mime_type: "audio/wav".into(),
            bytes: vec![1, 2, 3],
        },
    )
}

#[tokio::test]
async fn gemini_generation_edit_tts_and_transcription_use_native_requests() {
    let picture = json!([{"inlineData":{"mimeType":"image/png","data":"AQID"}}]);
    let mut fixture = HttpFixture::start([
        gemini(picture.clone()),
        gemini(picture),
        gemini(
            json!([{"inlineData":{"mimeType":"audio/L16; rate=24000; channels=1","data":"AQI="}}]),
        ),
        gemini(json!([{"text":"internal thought","thought":true},{"text":"fixture transcript"}])),
    ])
    .await;
    let provider = GeminiProvider::new("fixture-gemini", "unused")
        .with_base_url(format!("{}/v1beta", fixture.server.url));
    let mut image = ImageRequest::new("gemini-image-fixture", "draw an abstract circle");
    image.size = Some("2K".into());
    assert_eq!(
        provider.generate_images(&image).await.unwrap()[0].bytes,
        [1, 2, 3]
    );
    let generated = fixture.request("/v1beta/models/gemini-image-fixture:generateContent");
    assert_eq!(generated.headers["x-goog-api-key"], "fixture-gemini");
    assert_eq!(
        generated.json()["generationConfig"]["imageConfig"]["imageSize"],
        "2K"
    );
    assert_eq!(
        provider.edit_images(&edit(image)).await.unwrap()[0].mime_type,
        "image/png"
    );
    let edited = fixture
        .request("/v1beta/models/gemini-image-fixture:generateContent")
        .json();
    assert_eq!(
        edited["contents"][0]["parts"][1]["inlineData"]["data"],
        "AQID"
    );

    let mut speech = SpeechRequest::new("fixture-tts", "hello", "Kore");
    speech.response_format = AudioFormat::Wav;
    let wave = provider.synthesize(&speech).await.unwrap();
    assert_eq!(&wave.bytes[..4], b"RIFF");
    assert_eq!(&wave.bytes[24..28], &24000u32.to_le_bytes());
    assert_eq!(&wave.bytes[44..], &[1, 2]);
    let tts = fixture
        .request("/v1beta/models/fixture-tts:generateContent")
        .json();
    assert_eq!(
        tts["generationConfig"]["speechConfig"]["voiceConfig"]["prebuiltVoiceConfig"]["voiceName"],
        "Kore"
    );
    assert_eq!(
        provider.transcribe(&recording()).await.unwrap().text,
        "fixture transcript"
    );
    let stt = fixture
        .request("/v1beta/models/fixture-transcribe:generateContent")
        .json();
    assert_eq!(
        stt["contents"][0]["parts"][1]["inlineData"]["mimeType"],
        "audio/wav"
    );
    fixture.finished();
}

#[tokio::test]
async fn azure_multipart_xai_json_and_openrouter_chat_adapt_common_edits() {
    let response = || Json(json!({"data":[{"b64_json":"AQID"}]})).into_response();
    let mut fixture = HttpFixture::start([
        response(), response(), response(), response(),
        Json(json!({"choices":[{"message":{"images":[{"image_url":{"url":"data:image/png;base64,AQID"}}]}}]})).into_response(),
    ]).await;
    let azure = AzureImageProvider::new(&fixture.server.url, "fixture-azure").unwrap();
    let image = ImageRequest::new("deployed-image", "paint a square");
    assert_eq!(
        azure.generate_images(&image).await.unwrap()[0].bytes,
        [1, 2, 3]
    );
    let generation = fixture.request("/openai/v1/images/generations");
    assert_eq!(generation.headers["api-key"], "fixture-azure");
    assert_eq!(generation.json()["model"], "deployed-image");
    azure.edit_images(&edit(image.clone())).await.unwrap();
    let multipart = fixture.request("/openai/v1/images/edits");
    assert!(multipart.headers[header::CONTENT_TYPE]
        .to_str()
        .unwrap()
        .starts_with("multipart/form-data"));
    assert!(String::from_utf8_lossy(&multipart.bytes).contains("filename=\"source-0.png\""));

    let xai = XaiImageProvider::new("fixture-xai")
        .unwrap()
        .with_base_url(&fixture.server.url);
    let mut jpeg = image.clone();
    jpeg.output_format = ImageFormat::Jpeg;
    assert_eq!(
        xai.generate_images(&jpeg).await.unwrap()[0].mime_type,
        "image/jpeg"
    );
    let generation = fixture.request("/images/generations");
    assert_eq!(
        generation.headers[header::AUTHORIZATION],
        "Bearer fixture-xai"
    );
    assert_eq!(generation.json()["response_format"], "b64_json");
    let mut multiple = edit(jpeg);
    multiple.sources.push(multiple.sources[0].clone());
    xai.edit_images(&multiple).await.unwrap();
    let edited = fixture.request("/images/edits").json();
    assert_eq!(edited["images"][1]["url"], "data:image/png;base64,AQID");

    let router = OpenRouterMediaProvider::new("fixture-router")
        .unwrap()
        .with_base_url(&fixture.server.url);
    assert_eq!(
        router.edit_images(&edit(image)).await.unwrap()[0].bytes,
        [1, 2, 3]
    );
    let routed = fixture.request("/chat/completions").json();
    assert_eq!(routed["modalities"], json!(["image", "text"]));
    assert_eq!(
        routed["messages"][0]["content"][1]["image_url"]["url"],
        "data:image/png;base64,AQID"
    );
    fixture.finished();
}

#[tokio::test]
async fn media_errors_redact_provider_body_and_mistral_uses_native_voice_fields() {
    let mut fixture = HttpFixture::start([
        (
            StatusCode::TOO_MANY_REQUESTS,
            "fixture-sensitive-provider-payload",
        )
            .into_response(),
        Json(json!({"audio_data":"AQID"})).into_response(),
        Json(json!({"text":"fixture transcript"})).into_response(),
    ])
    .await;
    let provider = MistralAudioProvider::new("fixture-mistral")
        .unwrap()
        .with_base_url(&fixture.server.url);
    let mut speech = SpeechRequest::new("voxtral-fixture", "Hello", "voice-fixture");
    speech.response_format = AudioFormat::Aac;
    assert!(provider.synthesize(&speech).await.is_err());
    fixture.finished();

    speech.response_format = AudioFormat::Mp3;
    let error = provider.synthesize(&speech).await.unwrap_err();
    assert!(matches!(error, AiError::Api { status: 429, .. }));
    assert!(!error
        .to_string()
        .contains("fixture-sensitive-provider-payload"));
    let rejected = fixture.request("/audio/speech").json();
    assert_eq!(rejected["voice_id"], "voice-fixture");
    assert!(rejected.get("voice").is_none());
    assert_eq!(provider.synthesize(&speech).await.unwrap().bytes, [1, 2, 3]);
    fixture.request("/audio/speech");
    assert_eq!(
        provider.transcribe(&recording()).await.unwrap().text,
        "fixture transcript"
    );
    let transcription = fixture.request("/audio/transcriptions");
    assert!(String::from_utf8_lossy(&transcription.bytes).contains("filename=\"voice.wav\""));
    fixture.finished();
}

#[tokio::test]
async fn media_limits_reject_oversized_inputs_and_streaming_responses() {
    use axum::body::{Body, Bytes};
    use axum::response::Response;

    let chunk = Bytes::from(vec![b'a'; 1024 * 1024]);
    let mut fixture = HttpFixture::start([Response::new(Body::from_stream(
        futures::stream::iter((0..49).map(move |_| Ok::<_, std::io::Error>(chunk.clone()))),
    ))])
    .await;
    let gemini = GeminiProvider::new("fixture-gemini", "unused")
        .with_base_url(format!("{}/v1beta", fixture.server.url));
    let audio = TranscriptionRequest::new(
        "fixture",
        "huge.wav",
        Media {
            mime_type: "audio/wav".into(),
            bytes: vec![0; 12 * 1024 * 1024 + 1],
        },
    );
    assert!(gemini.transcribe(&audio).await.is_err());
    fixture.finished();

    let azure = AzureImageProvider::new(&fixture.server.url, "fixture-key").unwrap();
    let error = azure
        .generate_images(&ImageRequest::new("deployed-image", "fixture"))
        .await
        .unwrap_err();
    assert!(error
        .to_string()
        .contains("media response exceeds size limit"));
    fixture.request("/openai/v1/images/generations");
    fixture.finished();
}

#[cfg(feature = "bedrock-media")]
#[tokio::test]
async fn bedrock_invokes_titan_with_sigv4_and_distinct_native_tasks() {
    use rf_ai::{BedrockCredentials, BedrockImageProvider};
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVQIHWP4z8DwHwAFgAI/ScLbtAAAAABJRU5ErkJggg==";
    let result = || Json(json!({"images":[png]})).into_response();
    let mut fixture = HttpFixture::start([result(), result(), result()]).await;
    let provider = BedrockImageProvider::new(
        "us-west-2",
        BedrockCredentials::new(
            "FIXTURE_ACCESS",
            "fixture-secret",
            Some("fixture-token".into()),
            None,
            "loopback",
        ),
    )
    .unwrap()
    .with_endpoint(&fixture.server.url);
    let model = "amazon.titan-image-generator-v2:0";
    let endpoint = "/model/amazon.titan-image-generator-v2:0/invoke";
    let mut image = ImageRequest::new(model, "fixture drawing");
    image.size = Some("1024x1024".into());

    assert_eq!(
        provider.generate_images(&image).await.unwrap()[0].mime_type,
        "image/png"
    );
    let request = fixture.request(endpoint);
    let auth = request.headers[header::AUTHORIZATION].to_str().unwrap();
    assert!(auth.starts_with("AWS4-HMAC-SHA256 Credential=FIXTURE_ACCESS/"));
    assert!(auth.contains("/us-west-2/bedrock/aws4_request"));
    assert_eq!(request.headers["x-amz-security-token"], "fixture-token");
    assert!(request.headers.contains_key("x-amz-date"));
    assert_eq!(request.json()["taskType"], "TEXT_IMAGE");
    assert_eq!(request.json()["imageGenerationConfig"]["width"], 1024);
    assert!(!request
        .bytes
        .windows("fixture-secret".len())
        .any(|window| window == b"fixture-secret"));

    let mut request = edit(image);
    provider.edit_images(&request).await.unwrap();
    let variation = fixture.request(endpoint).json();
    assert_eq!(variation["taskType"], "IMAGE_VARIATION");
    assert_eq!(variation["imageVariationParams"]["images"][0], "AQID");

    request.mask = Some(request.sources[0].clone());
    provider.edit_images(&request).await.unwrap();
    let masked = fixture.request(endpoint).json();
    assert_eq!(masked["taskType"], "INPAINTING");
    assert_eq!(masked["inPaintingParams"]["maskImage"], "AQID");
    fixture.finished();
}

#[tokio::test]
async fn groq_and_openrouter_audio_use_their_compatible_endpoints() {
    let mut fixture = HttpFixture::start([
        Json(json!({"text":"groq transcript"})).into_response(),
        (
            [(header::CONTENT_TYPE, "audio/mpeg")],
            &b"fixture speech"[..],
        )
            .into_response(),
        Json(json!({"text":"router transcript"})).into_response(),
    ])
    .await;
    let groq = rf_ai::GroqTranscriptionProvider::new("fixture-groq")
        .unwrap()
        .with_base_url(format!("{}/openai/v1", fixture.server.url));
    let router = OpenRouterMediaProvider::new("fixture-router")
        .unwrap()
        .with_base_url(format!("{}/api/v1", fixture.server.url));
    let mut request = recording();
    request.language = Some("en".into());
    request.prompt = Some("product spelling".into());
    assert_eq!(
        groq.transcribe(&request).await.unwrap().text,
        "groq transcript"
    );
    let upload = fixture.request("/openai/v1/audio/transcriptions");
    assert_eq!(upload.headers[header::AUTHORIZATION], "Bearer fixture-groq");
    let fields = String::from_utf8_lossy(&upload.bytes);
    assert!(fields.contains("filename=\"voice.wav\"") && fields.contains("product spelling"));

    let speech = SpeechRequest::new("openai/fixture-tts", "Hi.", "voice-fixture");
    assert_eq!(
        router.synthesize(&speech).await.unwrap().bytes,
        b"fixture speech"
    );
    let synthesis = fixture.request("/api/v1/audio/speech");
    assert_eq!(
        synthesis.headers[header::AUTHORIZATION],
        "Bearer fixture-router"
    );
    assert_eq!(synthesis.json()["response_format"], "mp3");
    assert_eq!(
        router.transcribe(&request).await.unwrap().text,
        "router transcript"
    );
    fixture.request("/api/v1/audio/transcriptions");
    fixture.finished();
}
