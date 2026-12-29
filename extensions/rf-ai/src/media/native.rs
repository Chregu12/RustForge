use super::*;
use crate::GeminiProvider;
use serde_json::{json, Value};

#[derive(Clone)]
pub struct AzureImageProvider {
    client: reqwest::Client,
    resource: String,
    api_key: String,
}

impl AzureImageProvider {
    /// The resource is the Azure HTTPS origin. Image models are deployment names.
    pub fn new(resource: impl Into<String>, api_key: impl Into<String>) -> AiResult<Self> {
        Ok(Self {
            client: client()?,
            resource: resource.into(),
            api_key: api_key.into(),
        })
    }

    fn endpoint(&self, operation: &str) -> reqwest::RequestBuilder {
        self.client
            .post(crate::provider::protected_url(
                &self.resource,
                &format!("/openai/v1/images/{operation}"),
            ))
            .query(&[("api-version", "preview")])
            .header("api-key", &self.api_key)
    }
}

#[async_trait]
impl ImageProvider for AzureImageProvider {
    async fn generate_images(&self, request: &ImageRequest) -> AiResult<Vec<Media>> {
        openai_images(self.endpoint("generations"), request).await
    }
}

#[async_trait]
impl ImageEditProvider for AzureImageProvider {
    async fn edit_images(&self, request: &ImageEditRequest) -> AiResult<Vec<Media>> {
        openai_edit(self.endpoint("edits"), request).await
    }
}

#[derive(Clone)]
pub struct XaiImageProvider(OpenAiProvider);

impl XaiImageProvider {
    pub fn new(api_key: impl Into<String>) -> AiResult<Self> {
        let client = OpenAiProvider::try_new(api_key)
            .map_err(|_| invalid("could not configure xAI media transport"))?;
        Ok(Self(client.with_base_url("https://api.grok.com/v1")))
    }

    pub fn with_base_url(mut self, endpoint: impl Into<String>) -> Self {
        self.0 = self.0.with_base_url(endpoint);
        self
    }

    async fn request(&self, image: &ImageRequest, sources: &[Media]) -> AiResult<Vec<Media>> {
        validate_image(image)?;
        if image.output_format != ImageFormat::Jpeg || image.quality.is_some() {
            return Err(invalid(
                "xAI images use provider-native JPEG and no quality override",
            ));
        }
        let mut body = json!({"model":image.model,"prompt":image.prompt,"n":image.n,"response_format":"b64_json"});
        if let Some(resolution) = &image.size {
            if !matches!(resolution.as_str(), "1k" | "2k") {
                return Err(invalid("xAI resolution must be 1k or 2k"));
            }
            body["resolution"] = json!(resolution);
        }
        let endpoint = if sources.is_empty() {
            "/images/generations"
        } else {
            let images = sources.iter().map(|source| {
                validate_input_image(source)?;
                Ok(json!({"type":"image_url","url":format!("data:{};base64,{}", source.mime_type, STANDARD.encode(&source.bytes))}))
            }).collect::<AiResult<Vec<Value>>>()?;
            match images.as_slice() {
                [image] => body["image"] = image.clone(),
                _ => body["images"] = json!(images),
            }
            "/images/edits"
        };
        decode_images(
            image,
            media_json(self.0.endpoint(endpoint).json(&body)).await?,
        )
    }
}

#[async_trait]
impl ImageProvider for XaiImageProvider {
    async fn generate_images(&self, request: &ImageRequest) -> AiResult<Vec<Media>> {
        self.request(request, &[]).await
    }
}

#[async_trait]
impl ImageEditProvider for XaiImageProvider {
    async fn edit_images(&self, request: &ImageEditRequest) -> AiResult<Vec<Media>> {
        validate_sources(request, 5)?;
        self.request(&request.image, &request.sources).await
    }
}

fn validate_sources(request: &ImageEditRequest, maximum: usize) -> AiResult<()> {
    if request.mask.is_some() || !(1..=maximum).contains(&request.sources.len()) {
        return Err(invalid("unsupported mask or number of image sources"));
    }
    if request
        .sources
        .iter()
        .fold(0usize, |n, source| n.saturating_add(source.bytes.len()))
        > 12 * 1024 * 1024
    {
        return Err(invalid("combined inline images exceed size limit"));
    }
    Ok(())
}

fn validate_input_image(image: &Media) -> AiResult<()> {
    if !matches!(
        image.mime_type.as_str(),
        "image/png" | "image/jpeg" | "image/webp"
    ) || image.bytes.is_empty()
    {
        return Err(invalid("unsupported or empty image input"));
    }
    Ok(())
}

pub(super) fn client() -> AiResult<reqwest::Client> {
    rf_tls::http_client_builder()
        .map_err(|_| invalid("invalid media transport"))?
        .no_proxy()
        .timeout(std::time::Duration::from_secs(120))
        .build()
        .map_err(|_| invalid("invalid media transport"))
}

fn invalid(message: &str) -> AiError {
    AiError::Serialization(message.into())
}

#[derive(Deserialize)]
struct GeminiOutput {
    #[serde(default)]
    candidates: Vec<GeminiCandidate>,
}

#[derive(Deserialize)]
struct GeminiCandidate {
    content: Option<GeminiContent>,
    #[serde(rename = "finishReason")]
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct GeminiContent {
    parts: Vec<GeminiPart>,
}

#[derive(Deserialize)]
struct GeminiPart {
    text: Option<String>,
    #[serde(rename = "inlineData")]
    inline: Option<GeminiData>,
    #[serde(default)]
    thought: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiData {
    mime_type: String,
    data: String,
}

impl GeminiOutput {
    fn parts(self) -> AiResult<Vec<GeminiPart>> {
        let candidate = self
            .candidates
            .into_iter()
            .next()
            .ok_or_else(|| invalid("Gemini returned no media candidate"))?;
        if candidate
            .finish_reason
            .as_deref()
            .is_some_and(|reason| reason != "STOP")
        {
            return Err(invalid("Gemini did not complete the media request"));
        }
        candidate
            .content
            .map(|content| {
                content
                    .parts
                    .into_iter()
                    .filter(|part| !part.thought)
                    .collect()
            })
            .ok_or_else(|| invalid("Gemini returned empty media content"))
    }
}

fn gemini_inline(mime: &str, bytes: &[u8]) -> Value {
    json!({"inlineData":{"mimeType":mime,"data":STANDARD.encode(bytes)}})
}

async fn gemini_images(
    provider: &GeminiProvider,
    image: &ImageRequest,
    sources: &[Media],
) -> AiResult<Vec<Media>> {
    validate_image(image)?;
    if image.n != 1 || image.quality.is_some() {
        return Err(invalid(
            "Gemini native images accept one result and no quality override",
        ));
    }
    let mut config = json!({"responseModalities":["IMAGE"]});
    if let Some(size) = &image.size {
        if !matches!(size.as_str(), "1K" | "2K" | "4K") {
            return Err(invalid("Gemini image size must be 1K, 2K or 4K"));
        }
        config["imageConfig"] = json!({"imageSize":size});
    }
    let mut parts = vec![json!({"text": image.prompt})];
    for source in sources {
        validate_input_image(source)?;
        parts.push(gemini_inline(&source.mime_type, &source.bytes));
    }
    let response: GeminiOutput = media_json(
        provider
            .endpoint(&image.model, "generateContent")?
            .json(&json!({"contents":[{"role":"user","parts":parts}],"generationConfig":config})),
    )
    .await?;
    let mut images = Vec::new();
    for inline in response.parts()?.into_iter().filter_map(|part| part.inline) {
        if inline.mime_type != image.output_format.mime_type() {
            return Err(invalid("Gemini returned an image in a different format"));
        }
        images.push(Media {
            mime_type: inline.mime_type,
            bytes: decode_binary(&inline.data)?,
        });
    }
    if images.len() != 1 {
        return Err(invalid("Gemini returned an unexpected number of images"));
    }
    Ok(images)
}

#[async_trait]
impl ImageProvider for GeminiProvider {
    async fn generate_images(&self, request: &ImageRequest) -> AiResult<Vec<Media>> {
        gemini_images(self, request, &[]).await
    }
}

#[async_trait]
impl ImageEditProvider for GeminiProvider {
    async fn edit_images(&self, request: &ImageEditRequest) -> AiResult<Vec<Media>> {
        validate_sources(request, 5)?;
        gemini_images(self, &request.image, &request.sources).await
    }
}

#[async_trait]
impl SpeechProvider for GeminiProvider {
    async fn synthesize(&self, request: &SpeechRequest) -> AiResult<Media> {
        require_text(&request.input, "speech input")?;
        require_text(&request.voice, "speech voice")?;
        if !matches!(request.response_format, AudioFormat::Pcm | AudioFormat::Wav)
            || request
                .input
                .len()
                .saturating_add(request.instructions.as_ref().map_or(0, String::len))
                > 64 * 1024
        {
            return Err(invalid(
                "Gemini speech requires PCM or WAV and a bounded input",
            ));
        }
        let text = request.instructions.as_ref().map_or_else(
            || request.input.clone(),
            |instructions| format!("{instructions}\n\n{}", request.input),
        );
        let response: GeminiOutput = media_json(self.endpoint(&request.model, "generateContent")?.json(
            &json!({"contents":[{"parts":[{"text":text}]}],"generationConfig":{
                "responseModalities":["AUDIO"],
                "speechConfig":{"voiceConfig":{"prebuiltVoiceConfig":{"voiceName":request.voice}}}
            }})
        )).await?;
        let mut audio = response.parts()?.into_iter().filter_map(|part| part.inline);
        let inline = audio
            .next()
            .ok_or_else(|| invalid("Gemini returned no speech"))?;
        if audio.next().is_some() {
            return Err(invalid("Gemini returned multiple speech payloads"));
        }
        let bytes = decode_binary(&inline.data)?;
        if request.response_format == AudioFormat::Wav && inline.mime_type == "audio/wav" {
            return Ok(Media {
                mime_type: "audio/wav".into(),
                bytes,
            });
        }
        let mut mime = inline.mime_type.split(';').map(str::trim);
        let pcm = mime.next().is_some_and(|kind| {
            kind.eq_ignore_ascii_case("audio/l16") || kind.eq_ignore_ascii_case("audio/pcm")
        });
        let mut rate = None;
        let valid = mime.all(|parameter| match parameter.split_once('=') {
            Some((key, value)) if key.eq_ignore_ascii_case("rate") && rate.is_none() => {
                rate = value.trim().parse::<u32>().ok();
                rate.is_some()
            }
            Some((key, value)) if key.eq_ignore_ascii_case("channels") => value.trim() == "1",
            Some((key, value)) if key.eq_ignore_ascii_case("codec") => {
                value.trim().eq_ignore_ascii_case("pcm")
            }
            _ => false,
        });
        if !pcm || !valid || rate != Some(24000) || bytes.len() % 2 != 0 {
            return Err(invalid("unsupported Gemini speech sample format"));
        }
        Ok(if request.response_format == AudioFormat::Wav {
            Media {
                mime_type: "audio/wav".into(),
                bytes: pcm_as_wave(&bytes),
            }
        } else {
            Media {
                mime_type: "audio/pcm; rate=24000; channels=1".into(),
                bytes,
            }
        })
    }
}

fn pcm_as_wave(data: &[u8]) -> Vec<u8> {
    let size = data.len() as u32;
    let mut bytes = Vec::with_capacity(data.len() + 44);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(size + 36).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes()); // PCM
    bytes.extend_from_slice(&1u16.to_le_bytes()); // mono
    bytes.extend_from_slice(&24000u32.to_le_bytes());
    bytes.extend_from_slice(&48000u32.to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&size.to_le_bytes());
    bytes.extend_from_slice(data);
    bytes
}

#[async_trait]
impl TranscriptionProvider for GeminiProvider {
    async fn transcribe(&self, request: &TranscriptionRequest) -> AiResult<Transcript> {
        if !matches!(
            request.audio.mime_type.as_str(),
            "audio/mpeg"
                | "audio/mp3"
                | "audio/wav"
                | "audio/aiff"
                | "audio/aac"
                | "audio/ogg"
                | "audio/flac"
        ) || request.audio.bytes.is_empty()
            || request.audio.bytes.len() > 12 * 1024 * 1024
        {
            return Err(invalid("unsupported or oversized Gemini audio input"));
        }
        let mut prompt =
            "Transcribe this recording verbatim. Return only the transcript.".to_owned();
        if let Some(language) = &request.language {
            prompt.push_str(&format!(" The recording language is {language}."));
        }
        if let Some(context) = &request.prompt {
            prompt.push_str(&format!(" Context: {context}"));
        }
        if prompt.len() > 64 * 1024 {
            return Err(invalid("Gemini transcription prompt exceeds size limit"));
        }
        let response: GeminiOutput = media_json(self.endpoint(&request.model, "generateContent")?.json(
            &json!({"contents":[{"parts":[{"text":prompt},gemini_inline(&request.audio.mime_type,&request.audio.bytes)]}]})
        )).await?;
        let text = response
            .parts()?
            .into_iter()
            .filter_map(|part| part.text)
            .collect::<Vec<_>>()
            .join("");
        require_text(&text, "Gemini transcript")?;
        Ok(Transcript { text })
    }
}

/// Mistral's Voxtral speech and file transcription API.
#[derive(Clone)]
pub struct MistralAudioProvider(OpenAiProvider);

impl MistralAudioProvider {
    pub fn new(api_key: impl Into<String>) -> AiResult<Self> {
        Ok(Self(
            OpenAiProvider::try_new(api_key)
                .map_err(|_| invalid("could not configure Mistral media transport"))?
                .with_base_url("https://api.mistral.ai/v1"),
        ))
    }

    pub fn with_base_url(self, endpoint: impl Into<String>) -> Self {
        Self(self.0.with_base_url(endpoint))
    }
}

#[async_trait]
impl SpeechProvider for MistralAudioProvider {
    async fn synthesize(&self, request: &SpeechRequest) -> AiResult<Media> {
        require_text(&request.model, "speech model")?;
        require_text(&request.input, "speech input")?;
        require_text(&request.voice, "speech voice")?;
        if request.response_format == AudioFormat::Aac || request.input.len() > 64 * 1024 {
            return Err(invalid("unsupported Mistral speech format or input size"));
        }
        let body = json!({
            "model":request.model, "input":request.input, "voice_id":request.voice,
            "response_format": request.response_format
        });
        if request.instructions.is_some() {
            return Err(invalid(
                "Mistral speech style tags belong in the input text",
            ));
        }
        #[derive(Deserialize)]
        struct Audio {
            audio_data: String,
        }
        let audio: Audio = media_json(self.0.endpoint("/audio/speech").json(&body)).await?;
        Ok(Media {
            mime_type: request.response_format.mime_type().into(),
            bytes: decode_binary(&audio.audio_data)?,
        })
    }
}

#[async_trait]
impl TranscriptionProvider for MistralAudioProvider {
    async fn transcribe(&self, request: &TranscriptionRequest) -> AiResult<Transcript> {
        require_text(&request.model, "transcription model")?;
        if request.prompt.is_some() {
            return Err(invalid(
                "Mistral requires structured context bias instead of a transcription prompt",
            ));
        }
        let mut form = Form::new()
            .text("model", request.model.clone())
            .part("file", audio_part(request)?);
        if let Some(language) = &request.language {
            form = form.text("language", language.clone());
        }
        media_json(self.0.endpoint("/audio/transcriptions").multipart(form)).await
    }
}

/// OpenRouter image and OpenAI-compatible speech and transcription transport.
#[derive(Clone)]
pub struct OpenRouterMediaProvider(OpenAiProvider);

impl OpenRouterMediaProvider {
    pub fn new(api_key: impl Into<String>) -> AiResult<Self> {
        Ok(Self(
            OpenAiProvider::try_new(api_key)
                .map_err(|_| invalid("could not configure OpenRouter media transport"))?
                .with_base_url("https://openrouter.ai/api/v1"),
        ))
    }

    pub fn with_base_url(self, endpoint: impl Into<String>) -> Self {
        Self(self.0.with_base_url(endpoint))
    }

    async fn images(&self, request: &ImageRequest, sources: &[Media]) -> AiResult<Vec<Media>> {
        validate_image(request)?;
        if request.n != 1 || request.quality.is_some() {
            return Err(invalid(
                "OpenRouter images accept one result and no quality override",
            ));
        }
        let mut content = vec![json!({"type":"text","text":request.prompt})];
        for source in sources {
            validate_input_image(source)?;
            content.push(json!({"type":"image_url","image_url":{"url":
                format!("data:{};base64,{}", source.mime_type, STANDARD.encode(&source.bytes))
            }}));
        }
        let mut body = json!({"model":request.model,
            "modalities":["image","text"],
            "messages":[{"role":"user","content":content}]
        });
        if let Some(size) = &request.size {
            if !matches!(size.as_str(), "1K" | "2K" | "4K") {
                return Err(invalid("OpenRouter image size must be 1K, 2K or 4K"));
            }
            body["image_config"] = json!({"image_size":size});
        }
        let response: Value = media_json(self.0.endpoint("/chat/completions").json(&body)).await?;
        let images = response
            .pointer("/choices/0/message/images")
            .and_then(Value::as_array)
            .filter(|images| images.len() == 1)
            .ok_or_else(|| invalid("OpenRouter returned an unexpected number of images"))?;
        let url = images[0]
            .pointer("/image_url/url")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("OpenRouter returned no inline image"))?;
        let (format, encoded) = url
            .strip_prefix("data:")
            .and_then(|url| url.split_once(";base64,"))
            .filter(|(format, _)| *format == request.output_format.mime_type())
            .ok_or_else(|| invalid("OpenRouter returned an unsupported image representation"))?;
        Ok(vec![Media {
            mime_type: format.into(),
            bytes: decode_binary(encoded)?,
        }])
    }
}

#[async_trait]
impl ImageProvider for OpenRouterMediaProvider {
    async fn generate_images(&self, request: &ImageRequest) -> AiResult<Vec<Media>> {
        self.images(request, &[]).await
    }
}

#[async_trait]
impl ImageEditProvider for OpenRouterMediaProvider {
    async fn edit_images(&self, request: &ImageEditRequest) -> AiResult<Vec<Media>> {
        validate_sources(request, 5)?;
        self.images(&request.image, &request.sources).await
    }
}

#[async_trait]
impl SpeechProvider for OpenRouterMediaProvider {
    async fn synthesize(&self, request: &SpeechRequest) -> AiResult<Media> {
        self.0.synthesize(request).await
    }
}

#[async_trait]
impl TranscriptionProvider for OpenRouterMediaProvider {
    async fn transcribe(&self, request: &TranscriptionRequest) -> AiResult<Transcript> {
        self.0.transcribe(request).await
    }
}

/// Groq's OpenAI-compatible synchronous file transcription API.
#[derive(Clone)]
pub struct GroqTranscriptionProvider(OpenAiProvider);

impl GroqTranscriptionProvider {
    pub fn new(api_key: impl Into<String>) -> AiResult<Self> {
        Ok(Self(
            OpenAiProvider::try_new(api_key)
                .map_err(|_| invalid("could not configure Groq media transport"))?
                .with_base_url("https://api.groq.com/openai/v1"),
        ))
    }

    pub fn with_base_url(self, endpoint: impl Into<String>) -> Self {
        Self(self.0.with_base_url(endpoint))
    }
}

#[async_trait]
impl TranscriptionProvider for GroqTranscriptionProvider {
    async fn transcribe(&self, request: &TranscriptionRequest) -> AiResult<Transcript> {
        self.0.transcribe(request).await
    }
}
