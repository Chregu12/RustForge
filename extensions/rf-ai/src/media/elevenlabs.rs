//! ElevenLabs speech and synchronous transcription.

use async_trait::async_trait;
use reqwest::multipart::Form;
use serde_json::json;

use super::{
    audio_part, media_json, read_audio, require_text, send_media, AudioFormat, Media,
    SpeechProvider, SpeechRequest, Transcript, TranscriptionProvider, TranscriptionRequest,
};
use crate::{AiError, AiResult};

#[derive(Clone)]
pub struct ElevenLabsProvider {
    key: String,
    base_url: String,
    client: reqwest::Client,
}

impl ElevenLabsProvider {
    pub fn new(key: impl Into<String>) -> Self {
        Self::try_new(key).expect("failed to initialize ElevenLabs HTTP client")
    }

    pub fn try_new(key: impl Into<String>) -> Result<Self, rf_tls::Error> {
        Ok(Self {
            key: key.into(),
            base_url: "https://api.elevenlabs.io/v1".into(),
            client: rf_tls::http_client_builder()?
                .no_proxy()
                .timeout(std::time::Duration::from_secs(120))
                .build()
                .map_err(rf_tls::Error::Http)?,
        })
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    fn post(&self, path: &str) -> reqwest::RequestBuilder {
        self.client
            .post(crate::provider::protected_url(&self.base_url, path))
            .header("xi-api-key", &self.key)
    }
}

#[async_trait]
impl SpeechProvider for ElevenLabsProvider {
    async fn synthesize(&self, request: &SpeechRequest) -> AiResult<Media> {
        require_text(&request.model, "speech model")?;
        require_text(&request.input, "speech input")?;
        if request.input.len() > 64 * 1024
            || request.instructions.is_some()
            || request.voice.is_empty()
            || !request
                .voice
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
        {
            return Err(AiError::Serialization(
                "ElevenLabs requires a bounded input and voice ID and accepts no separate instructions".into(),
            ));
        }
        let output = match request.response_format {
            AudioFormat::Mp3 => "mp3_44100_128",
            AudioFormat::Pcm => "pcm_16000",
            AudioFormat::Wav => "wav_44100",
            _ => {
                return Err(AiError::Serialization(
                    "unsupported output format for ElevenLabs speech".into(),
                ))
            }
        };
        let response = send_media(
            self.post(&format!("/text-to-speech/{}", request.voice))
                .query(&[("output_format", output)])
                .json(&json!({"text":request.input,"model_id":request.model})),
        )
        .await?;
        read_audio(response, request.response_format).await
    }
}

#[async_trait]
impl TranscriptionProvider for ElevenLabsProvider {
    async fn transcribe(&self, request: &TranscriptionRequest) -> AiResult<Transcript> {
        require_text(&request.model, "transcription model")?;
        if request.prompt.is_some() {
            return Err(AiError::Serialization(
                "ElevenLabs transcription does not accept a prompt through this adapter".into(),
            ));
        }
        let mut form = Form::new()
            .text("model_id", request.model.clone())
            .text("timestamps_granularity", "none")
            .part("file", audio_part(request)?);
        if let Some(language) = &request.language {
            form = form.text("language_code", language.clone());
        }
        media_json(self.post("/speech-to-text").multipart(form)).await
    }
}
