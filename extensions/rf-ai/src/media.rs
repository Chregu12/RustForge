//! Provider-native generation and transcription.
//!
//! Media is returned as bytes. Applications decide where to store it and which
//! user may access it.

use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use reqwest::multipart::{Form, Part};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::provider::OpenAiProvider;
use crate::{AiError, AiResult};

#[cfg(feature = "bedrock-media")]
mod bedrock;
#[cfg(feature = "bedrock-media")]
pub use bedrock::{BedrockCredentials, BedrockImageProvider};
mod elevenlabs;
mod native;
pub use elevenlabs::ElevenLabsProvider;
pub use native::{
    AzureImageProvider, GroqTranscriptionProvider, MistralAudioProvider, OpenRouterMediaProvider,
    XaiImageProvider,
};

/// Generated binary media and its MIME type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Media {
    pub mime_type: String,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ImageFormat {
    Png,
    Jpeg,
    Webp,
}

impl ImageFormat {
    fn name(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpeg",
            Self::Webp => "webp",
        }
    }

    fn mime_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Webp => "image/webp",
        }
    }
}

/// Parameters for image generation. The selected model controls accepted
/// dimensions, quality, output formats and number of images.
#[derive(Debug, Clone, Serialize)]
pub struct ImageRequest {
    pub model: String,
    pub prompt: String,
    pub n: u8,
    pub output_format: ImageFormat,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quality: Option<String>,
}

impl ImageRequest {
    pub fn new(model: impl Into<String>, prompt: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            prompt: prompt.into(),
            n: 1,
            output_format: ImageFormat::Png,
            size: None,
            quality: None,
        }
    }
}

#[async_trait]
pub trait ImageProvider: Send + Sync {
    async fn generate_images(&self, request: &ImageRequest) -> AiResult<Vec<Media>>;
}

#[derive(Deserialize)]
struct Images {
    data: Vec<Image>,
}

#[derive(Deserialize)]
struct Image {
    b64_json: String,
    mime_type: Option<String>,
}

#[async_trait]
impl ImageProvider for OpenAiProvider {
    async fn generate_images(&self, request: &ImageRequest) -> AiResult<Vec<Media>> {
        openai_images(self.endpoint("/images/generations"), request).await
    }
}

/// Edit supplied image bytes with an optional PNG mask.
#[derive(Debug, Clone)]
pub struct ImageEditRequest {
    pub image: ImageRequest,
    pub sources: Vec<Media>,
    pub mask: Option<Media>,
}

#[async_trait]
pub trait ImageEditProvider: Send + Sync {
    async fn edit_images(&self, request: &ImageEditRequest) -> AiResult<Vec<Media>>;
}

#[async_trait]
impl ImageEditProvider for OpenAiProvider {
    async fn edit_images(&self, request: &ImageEditRequest) -> AiResult<Vec<Media>> {
        openai_edit(self.endpoint("/images/edits"), request).await
    }
}

async fn openai_images(
    endpoint: reqwest::RequestBuilder,
    request: &ImageRequest,
) -> AiResult<Vec<Media>> {
    validate_image(request)?;
    decode_images(request, media_json(endpoint.json(request)).await?)
}

async fn openai_edit(
    endpoint: reqwest::RequestBuilder,
    request: &ImageEditRequest,
) -> AiResult<Vec<Media>> {
    let image = &request.image;
    validate_image(image)?;
    if !(1..=16).contains(&request.sources.len()) {
        return Err(AiError::Serialization(
            "invalid image count or number of edit sources".into(),
        ));
    }
    let total_bytes = request
        .sources
        .iter()
        .chain(request.mask.iter())
        .fold(0usize, |total, source| {
            total.saturating_add(source.bytes.len())
        });
    if total_bytes > 64 * 1024 * 1024 {
        return Err(AiError::Serialization(
            "combined image input exceeds size limit".into(),
        ));
    }
    let mut form = Form::new()
        .text("model", image.model.clone())
        .text("prompt", image.prompt.clone())
        .text("n", image.n.to_string())
        .text("output_format", image.output_format.name());
    if let Some(size) = &image.size {
        form = form.text("size", size.clone());
    }
    if let Some(quality) = &image.quality {
        form = form.text("quality", quality.clone());
    }
    let field = if request.sources.len() == 1 {
        "image"
    } else {
        "image[]"
    };
    for (index, source) in request.sources.iter().enumerate() {
        form = form.part(field, image_part(source, &format!("source-{index}"))?);
    }
    if let Some(mask) = &request.mask {
        if mask.mime_type != "image/png" {
            return Err(AiError::Serialization("image edit mask must be PNG".into()));
        }
        form = form.part("mask", image_part(mask, "mask")?);
    }
    let output: Images = media_json(endpoint.multipart(form)).await?;
    decode_images(image, output)
}

fn validate_image(image: &ImageRequest) -> AiResult<()> {
    require_text(&image.model, "image model")?;
    require_text(&image.prompt, "image prompt")?;
    if !(1..=10).contains(&image.n) || image.prompt.len() > 64 * 1024 {
        return Err(AiError::Serialization(
            "invalid image count or prompt size".into(),
        ));
    }
    Ok(())
}

async fn send_media(request: reqwest::RequestBuilder) -> AiResult<reqwest::Response> {
    let response = request.send().await.map_err(reqwest::Error::without_url)?;
    let status = response.status();
    if !status.is_success() {
        return Err(AiError::Api {
            status: status.as_u16(),
            body: "media provider rejected request".into(),
        });
    }
    Ok(response)
}

async fn media_json<T: DeserializeOwned>(request: reqwest::RequestBuilder) -> AiResult<T> {
    let mut response = send_media(request).await?;
    const LIMIT: usize = 48 * 1024 * 1024;
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)?
    {
        if chunk.len() > LIMIT - bytes.len() {
            return Err(AiError::Serialization(
                "media response exceeds size limit".into(),
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| AiError::Serialization("invalid media response".into()))
}

fn image_part(media: &Media, stem: &str) -> AiResult<Part> {
    let extension = match media.mime_type.as_str() {
        "image/png" => "png",
        "image/jpeg" => "jpeg",
        "image/webp" => "webp",
        _ => {
            return Err(AiError::Serialization(
                "unsupported image edit MIME type".into(),
            ))
        }
    };
    if media.bytes.is_empty() || media.bytes.len() > 32 * 1024 * 1024 {
        return Err(AiError::Serialization(
            "empty or oversized image edit input".into(),
        ));
    }
    Ok(Part::bytes(media.bytes.clone())
        .file_name(format!("{stem}.{extension}"))
        .mime_str(&media.mime_type)?)
}

fn decode_images(request: &ImageRequest, output: Images) -> AiResult<Vec<Media>> {
    if output.data.len() != usize::from(request.n) {
        return Err(AiError::Serialization("unexpected image count".into()));
    }
    output
        .data
        .into_iter()
        .map(|image| {
            if image
                .mime_type
                .as_deref()
                .is_some_and(|mime| mime != request.output_format.mime_type())
            {
                return Err(AiError::Serialization(
                    "provider returned a different image format".into(),
                ));
            }
            let bytes = decode_binary(&image.b64_json)?;
            Ok(Media {
                mime_type: request.output_format.mime_type().into(),
                bytes,
            })
        })
        .collect()
}

fn decode_binary(encoded: &str) -> AiResult<Vec<u8>> {
    if encoded.len() > 44 * 1024 * 1024 {
        return Err(AiError::Serialization(
            "encoded media exceeds size limit".into(),
        ));
    }
    let bytes = STANDARD
        .decode(encoded)
        .map_err(|_| AiError::Serialization("invalid base64 media".into()))?;
    if bytes.is_empty() || bytes.len() > 32 * 1024 * 1024 {
        return Err(AiError::Serialization("empty or oversized media".into()));
    }
    Ok(bytes)
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioFormat {
    Mp3,
    Opus,
    Aac,
    Flac,
    Wav,
    Pcm,
}

impl AudioFormat {
    fn mime_type(self) -> &'static str {
        match self {
            Self::Mp3 => "audio/mpeg",
            Self::Opus => "audio/ogg; codecs=opus",
            Self::Aac => "audio/aac",
            Self::Flac => "audio/flac",
            Self::Wav => "audio/wav",
            Self::Pcm => "application/octet-stream",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SpeechRequest {
    pub model: String,
    pub input: String,
    pub voice: String,
    pub response_format: AudioFormat,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
}

impl SpeechRequest {
    pub fn new(
        model: impl Into<String>,
        input: impl Into<String>,
        voice: impl Into<String>,
    ) -> Self {
        Self {
            model: model.into(),
            input: input.into(),
            voice: voice.into(),
            response_format: AudioFormat::Mp3,
            instructions: None,
        }
    }
}

#[async_trait]
pub trait SpeechProvider: Send + Sync {
    async fn synthesize(&self, request: &SpeechRequest) -> AiResult<Media>;
}

#[async_trait]
impl SpeechProvider for OpenAiProvider {
    async fn synthesize(&self, request: &SpeechRequest) -> AiResult<Media> {
        require_text(&request.model, "speech model")?;
        require_text(&request.input, "speech input")?;
        require_text(&request.voice, "speech voice")?;
        if request
            .input
            .len()
            .saturating_add(request.instructions.as_ref().map_or(0, String::len))
            > 64 * 1024
        {
            return Err(AiError::Serialization(
                "speech input exceeds size limit".into(),
            ));
        }
        let response = send_media(self.endpoint("/audio/speech").json(request)).await?;
        read_audio(response, request.response_format).await
    }
}

#[derive(Debug, Clone)]
pub struct TranscriptionRequest {
    pub model: String,
    pub file_name: String,
    pub audio: Media,
    pub language: Option<String>,
    pub prompt: Option<String>,
}

impl TranscriptionRequest {
    pub fn new(model: impl Into<String>, file_name: impl Into<String>, audio: Media) -> Self {
        Self {
            model: model.into(),
            file_name: file_name.into(),
            audio,
            language: None,
            prompt: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Transcript {
    pub text: String,
}

#[async_trait]
pub trait TranscriptionProvider: Send + Sync {
    async fn transcribe(&self, request: &TranscriptionRequest) -> AiResult<Transcript>;
}

#[async_trait]
impl TranscriptionProvider for OpenAiProvider {
    async fn transcribe(&self, request: &TranscriptionRequest) -> AiResult<Transcript> {
        require_text(&request.model, "transcription model")?;
        let mut form = Form::new()
            .text("model", request.model.clone())
            .text("response_format", "json")
            .part("file", audio_part(request)?);
        if let Some(language) = &request.language {
            form = form.text("language", language.clone());
        }
        if let Some(prompt) = &request.prompt {
            form = form.text("prompt", prompt.clone());
        }
        media_json(self.endpoint("/audio/transcriptions").multipart(form)).await
    }
}

fn audio_part(request: &TranscriptionRequest) -> AiResult<Part> {
    require_text(&request.file_name, "audio file name")?;
    if request.file_name.contains(['/', '\\', '\r', '\n', '\0'])
        || request.audio.bytes.is_empty()
        || request.audio.bytes.len() > 25 * 1024 * 1024
    {
        return Err(AiError::Serialization("invalid audio file".into()));
    }
    Ok(Part::bytes(request.audio.bytes.clone())
        .file_name(request.file_name.clone())
        .mime_str(&request.audio.mime_type)?)
}

async fn read_audio(mut response: reqwest::Response, format: AudioFormat) -> AiResult<Media> {
    let mut bytes = Vec::new();
    const MAX: usize = 32 * 1024 * 1024;
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > MAX - bytes.len() {
            return Err(AiError::Serialization(
                "provider returned oversized speech audio".into(),
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    if bytes.is_empty() {
        return Err(AiError::Serialization(
            "provider returned empty speech audio".into(),
        ));
    }
    Ok(Media {
        mime_type: format.mime_type().into(),
        bytes,
    })
}

fn require_text(value: &str, field: &str) -> AiResult<()> {
    if value.trim().is_empty() {
        return Err(AiError::Serialization(format!("{field} must not be empty")));
    }
    Ok(())
}
