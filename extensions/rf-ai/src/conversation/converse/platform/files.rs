//! Bounded native Slack and Telegram attachment transfers.

use reqwest::{
    multipart::{Form, Part},
    Method, Url,
};
use serde_json::json;

use super::{chat_json, outbound, string, AdapterError, Slack, Telegram};

const MAX_FILE: usize = 8 * 1024 * 1024;

/// A platform attachment fetched by an application-authorized file reference.
pub struct PlatformAttachment {
    pub id: String,
    pub name: String,
    pub bytes: Vec<u8>,
}

fn filename(name: &str) -> bool {
    !name.trim().is_empty()
        && name.len() <= 128
        && !name
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '/' | '\\'))
        && !matches!(name, "." | "..")
}

fn validate_upload(name: &str, bytes: &[u8]) -> Result<(), AdapterError> {
    if !filename(name) || bytes.is_empty() || bytes.len() > MAX_FILE {
        return Err(AdapterError::Invalid);
    }
    Ok(())
}

async fn receive_file(request: reqwest::RequestBuilder) -> Result<Vec<u8>, AdapterError> {
    let mut response = outbound(request).await?;
    if response
        .content_length()
        .is_some_and(|length| length > MAX_FILE as u64)
    {
        return Err(AdapterError::Delivery);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| AdapterError::Delivery)? {
        if chunk.len() > MAX_FILE - bytes.len() {
            return Err(AdapterError::Delivery);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

impl Slack {
    fn file_url(&self, value: &str, upload: bool) -> Result<Url, AdapterError> {
        let url = Url::parse(value).map_err(|_| AdapterError::Delivery)?;
        let production = url.scheme() == "https"
            && url.host_str() == Some("files.slack.com")
            && url.port_or_known_default() == Some(443);
        let fixture = self.http.base.scheme() == "http" && url.origin() == self.http.base.origin();
        if !(production || fixture)
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
            || (upload && !url.path().starts_with("/upload/"))
        {
            return Err(AdapterError::Delivery);
        }
        Ok(url)
    }

    /// Upload raw bytes to Slack's transfer endpoint before completing the native share.
    /// The Slack bearer is sent only to Slack API operations.
    pub async fn upload_attachment(
        &self,
        channel: &str,
        name: &str,
        bytes: &[u8],
    ) -> Result<String, AdapterError> {
        self.validate_action_target(channel)?;
        validate_upload(name, bytes)?;
        let length = bytes.len().to_string();
        let transfer = chat_json(
            self.http
                .post(&["files.getUploadURLExternal"])?
                .bearer_auth(&self.bot_token)
                .form(&[("filename", name), ("length", length.as_str())]),
        )
        .await?;
        let id = string(&transfer, "file_id")?;
        if !super::operations::identifier(id, 128) {
            return Err(AdapterError::Delivery);
        }
        let upload = self.file_url(string(&transfer, "upload_url")?, true)?;
        outbound(
            self.http
                .client
                .post(upload)
                .header("content-type", "application/octet-stream")
                .body(bytes.to_vec()),
        )
        .await?;
        chat_json(
            self.http
                .post(&["files.completeUploadExternal"])?
                .bearer_auth(&self.bot_token)
                .json(&json!({"files":[{"id":id,"title":name}], "channel_id":channel})),
        )
        .await?;
        Ok(id.into())
    }

    /// Resolve Slack file metadata and download only from its pinned private file origin.
    pub async fn download_attachment(&self, id: &str) -> Result<PlatformAttachment, AdapterError> {
        if !super::operations::identifier(id, 128) {
            return Err(AdapterError::Invalid);
        }
        let details = chat_json(
            self.http
                .request(Method::GET, &["files.info"])?
                .bearer_auth(&self.bot_token)
                .query(&[("file", id)]),
        )
        .await?;
        let file = &details["file"];
        if file["id"] != id
            || file["size"]
                .as_u64()
                .is_some_and(|size| size > MAX_FILE as u64)
        {
            return Err(AdapterError::Delivery);
        }
        let url = self.file_url(
            file["url_private_download"]
                .as_str()
                .or_else(|| file["url_private"].as_str())
                .ok_or(AdapterError::Delivery)?,
            false,
        )?;
        let name = file["name"]
            .as_str()
            .filter(|name| filename(name))
            .ok_or(AdapterError::Delivery)?;
        let bytes = receive_file(self.http.client.get(url).bearer_auth(&self.bot_token)).await?;
        Ok(PlatformAttachment {
            id: id.into(),
            name: name.into(),
            bytes,
        })
    }
}

impl Telegram {
    /// Send a document to a private chat or configured group.
    pub async fn upload_attachment(
        &self,
        chat: i64,
        topic: Option<i64>,
        name: &str,
        bytes: &[u8],
    ) -> Result<String, AdapterError> {
        self.validate_action_chat(chat)?;
        validate_upload(name, bytes)?;
        let mut form = Form::new().text("chat_id", chat.to_string()).part(
            "document",
            Part::bytes(bytes.to_vec()).file_name(name.to_owned()),
        );
        if let Some(topic) = topic {
            if topic <= 0 {
                return Err(AdapterError::Invalid);
            }
            form = form.text("message_thread_id", topic.to_string());
        }
        let response = chat_json(
            self.http
                .post(&[&format!("bot{}", self.bot_token), "sendDocument"])?
                .multipart(form),
        )
        .await?;
        if response["result"]["chat"]["id"].as_i64() != Some(chat) {
            return Err(AdapterError::Delivery);
        }
        Ok(string(&response["result"]["document"], "file_id")?.into())
    }

    /// Resolve a file ID and fetch the bytes from this bot's pinned Telegram API.
    pub async fn download_attachment(&self, id: &str) -> Result<PlatformAttachment, AdapterError> {
        if !super::operations::identifier(id, 1024) {
            return Err(AdapterError::Invalid);
        }
        let bot = format!("bot{}", self.bot_token);
        let file = chat_json(
            self.http
                .post(&[&bot, "getFile"])?
                .json(&json!({"file_id":id})),
        )
        .await?;
        let result = &file["result"];
        if result["file_id"] != id
            || result["file_size"]
                .as_u64()
                .is_some_and(|size| size > MAX_FILE as u64)
        {
            return Err(AdapterError::Delivery);
        }
        let path = string(result, "file_path")?;
        let segments = path.split('/').collect::<Vec<_>>();
        if path.len() > 512 || segments.is_empty() || !segments.iter().all(|part| filename(part)) {
            return Err(AdapterError::Delivery);
        }
        let name = segments.last().ok_or(AdapterError::Delivery)?.to_string();
        let mut endpoint = vec!["file", &bot];
        endpoint.extend_from_slice(&segments);
        let bytes = receive_file(self.http.request(Method::GET, &endpoint)?).await?;
        Ok(PlatformAttachment {
            id: id.into(),
            name,
            bytes,
        })
    }
}
