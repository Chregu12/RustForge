//! Amazon Titan's model-specific JSON over Bedrock Runtime InvokeModel.

use super::*;
use aws_sigv4::{
    http_request::{sign, SignableBody, SignableRequest, SigningSettings},
    sign::v4,
};
use serde_json::{json, Map, Value};
use std::time::SystemTime;

pub use aws_credential_types::Credentials as BedrockCredentials;

#[derive(Clone)]
pub struct BedrockImageProvider {
    region: String,
    endpoint: String,
    credentials: BedrockCredentials,
    client: reqwest::Client,
}

impl BedrockImageProvider {
    pub fn new(region: impl Into<String>, credentials: BedrockCredentials) -> AiResult<Self> {
        let region = region.into();
        if region.is_empty()
            || region.len() > 32
            || region.starts_with('-')
            || region.ends_with('-')
            || !region
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
            || credentials.access_key_id().is_empty()
            || credentials.secret_access_key().is_empty()
        {
            return Err(invalid("invalid Bedrock region or credentials"));
        }
        let suffix = if region.starts_with("cn-") {
            "amazonaws.com.cn"
        } else {
            "amazonaws.com"
        };
        Ok(Self {
            endpoint: format!("https://bedrock-runtime.{region}.{suffix}"),
            region,
            credentials,
            client: super::native::client()?,
        })
    }

    /// Select a trusted custom HTTPS endpoint or an explicit loopback fixture.
    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint = endpoint.into();
        self
    }

    async fn invoke(
        &self,
        image: &ImageRequest,
        task: &str,
        params: Value,
    ) -> AiResult<Vec<Media>> {
        validate_image(image)?;
        if !matches!(
            image.model.as_str(),
            "amazon.titan-image-generator-v1:0" | "amazon.titan-image-generator-v2:0"
        ) || image.output_format != ImageFormat::Png
            || image.n > 5
            || image.prompt.chars().count() > 512
        {
            return Err(invalid(
                "unsupported Titan model, output format, image count or prompt size",
            ));
        }
        let mut config = json!({"numberOfImages":image.n});
        if let Some(size) = &image.size {
            let (width, height) = size
                .split_once('x')
                .and_then(|(width, height)| {
                    Some((width.parse::<u16>().ok()?, height.parse::<u16>().ok()?))
                })
                .filter(|(width, height)| {
                    [*width, *height]
                        .iter()
                        .all(|size| (320..=1408).contains(size) && size % 64 == 0)
                })
                .ok_or_else(|| invalid("invalid Titan image dimensions"))?;
            config["width"] = json!(width);
            config["height"] = json!(height);
        }
        if let Some(quality) = &image.quality {
            if !matches!(quality.as_str(), "standard" | "premium") {
                return Err(invalid("invalid Titan image quality"));
            }
            config["quality"] = json!(quality);
        }
        let key = match task {
            "TEXT_IMAGE" => "textToImageParams",
            "IMAGE_VARIATION" => "imageVariationParams",
            _ => "inPaintingParams",
        };
        let mut body = Map::from_iter([
            ("taskType".into(), json!(task)),
            ("imageGenerationConfig".into(), config),
        ]);
        body.insert(key.into(), params);
        let endpoint = crate::provider::protected_url(
            &self.endpoint,
            &format!("/model/{}/invoke", image.model),
        );
        if endpoint.is_empty() {
            return Err(invalid("invalid Bedrock endpoint"));
        }
        let body = serde_json::to_vec(&body)?;
        let identity = self.credentials.clone().into();
        let signing = v4::SigningParams::builder()
            .identity(&identity)
            .region(&self.region)
            .name("bedrock")
            .time(SystemTime::now())
            .settings(SigningSettings::default())
            .build()
            .map_err(|_| invalid("could not configure Bedrock signing"))?
            .into();
        let headers = [
            ("accept", "application/json"),
            ("content-type", "application/json"),
        ];
        let request = SignableRequest::new(
            "POST",
            &endpoint,
            headers.into_iter(),
            SignableBody::Bytes(&body),
        )
        .map_err(|_| invalid("could not sign Bedrock request"))?;
        let (instructions, _) = sign(request, &signing)
            .map_err(|_| invalid("could not sign Bedrock request"))?
            .into_parts();
        let mut request = self.client.post(endpoint).body(body);
        for (name, value) in headers {
            request = request.header(name, value);
        }
        for (name, value) in instructions.headers() {
            let mut header = reqwest::header::HeaderValue::from_str(value)
                .map_err(|_| invalid("could not set signed Bedrock headers"))?;
            header.set_sensitive(matches!(name, "authorization" | "x-amz-security-token"));
            request = request.header(name, header);
        }
        #[derive(Deserialize)]
        struct TitanOutput {
            #[serde(default)]
            images: Vec<String>,
            error: Option<String>,
        }
        let output: TitanOutput = media_json(request).await?;
        if output.error.is_some() || output.images.len() != usize::from(image.n) {
            return Err(invalid("Bedrock did not return the requested images"));
        }
        output
            .images
            .into_iter()
            .map(|encoded| {
                let bytes = decode_binary(&encoded)?;
                if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
                    return Err(invalid("Bedrock returned an invalid PNG representation"));
                }
                Ok(Media {
                    mime_type: "image/png".into(),
                    bytes,
                })
            })
            .collect()
    }
}

#[async_trait]
impl ImageProvider for BedrockImageProvider {
    async fn generate_images(&self, request: &ImageRequest) -> AiResult<Vec<Media>> {
        self.invoke(request, "TEXT_IMAGE", json!({"text":request.prompt}))
            .await
    }
}

#[async_trait]
impl ImageEditProvider for BedrockImageProvider {
    async fn edit_images(&self, request: &ImageEditRequest) -> AiResult<Vec<Media>> {
        if !(1..=5).contains(&request.sources.len()) {
            return Err(invalid("Titan edits require one to five image sources"));
        }
        if request
            .sources
            .iter()
            .chain(request.mask.iter())
            .fold(0usize, |size, source| {
                size.saturating_add(source.bytes.len())
            })
            > 12 * 1024 * 1024
        {
            return Err(invalid("combined Titan edit inputs exceed size limit"));
        }
        let mut sources = request
            .sources
            .iter()
            .map(inline_image)
            .collect::<AiResult<Vec<_>>>()?;
        if let Some(mask) = &request.mask {
            if request.sources.len() != 1 || mask.mime_type != "image/png" {
                return Err(invalid(
                    "Titan inpainting requires one source and a PNG mask",
                ));
            }
            self.invoke(&request.image, "INPAINTING", json!({
                "text":request.image.prompt,"image":sources.remove(0),"maskImage":inline_image(mask)?
            })).await
        } else {
            self.invoke(
                &request.image,
                "IMAGE_VARIATION",
                json!({
                    "text":request.image.prompt,"images":sources
                }),
            )
            .await
        }
    }
}

fn inline_image(image: &Media) -> AiResult<String> {
    if image.bytes.is_empty()
        || image.bytes.len() > 4 * 1024 * 1024
        || !matches!(image.mime_type.as_str(), "image/png" | "image/jpeg")
    {
        return Err(invalid("unsupported or oversized Titan image input"));
    }
    Ok(STANDARD.encode(&image.bytes))
}

fn invalid(message: &str) -> AiError {
    AiError::Serialization(message.into())
}
