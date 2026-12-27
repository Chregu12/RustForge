//! Explicit OpenAI vector store and hosted file search operations.

use reqwest::{
    multipart::{Form, Part},
    Method,
};
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::{AiError, AiResult, OpenAiProvider};

#[derive(Clone)]
pub struct OpenAiVectorStore {
    provider: OpenAiProvider,
    id: String,
}

#[derive(Debug, Deserialize)]
pub struct VectorFile {
    pub id: String,
    pub status: String,
}

#[derive(Debug, Deserialize)]
pub struct VectorSearchHit {
    pub file_id: String,
    pub filename: String,
    pub score: f64,
    pub content: Vec<VectorExcerpt>,
}

#[derive(Debug, Deserialize)]
pub struct VectorExcerpt {
    pub text: String,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
pub struct FileCitation {
    pub file_id: String,
    pub filename: String,
    pub index: usize,
}

#[derive(Debug)]
pub struct FileSearchAnswer {
    pub text: String,
    pub citations: Vec<FileCitation>,
}

#[derive(Deserialize)]
struct Identified {
    id: String,
}

impl OpenAiProvider {
    /// Bind an application-authorized existing vector store.
    pub fn vector_store(&self, id: impl Into<String>) -> AiResult<OpenAiVectorStore> {
        let id = id.into();
        valid_id(&id)?;
        Ok(OpenAiVectorStore {
            provider: self.clone(),
            id,
        })
    }

    pub async fn create_vector_store(&self, name: &str) -> AiResult<OpenAiVectorStore> {
        if name.trim().is_empty() || name.len() > 256 {
            return Err(invalid("invalid vector-store name"));
        }
        let created: Identified =
            decoded(self.endpoint("/vector_stores").json(&json!({"name":name}))).await?;
        self.vector_store(created.id)
    }

    /// Explicitly upload user-provided document bytes. This persists the
    /// document with the configured provider until it is deleted.
    pub async fn upload_vector_file(&self, filename: &str, bytes: Vec<u8>) -> AiResult<String> {
        super::validate_file(filename, &bytes)?;
        let form = Form::new()
            .text("purpose", "assistants")
            .part("file", Part::bytes(bytes).file_name(filename.to_owned()));
        let file: Identified = decoded(self.endpoint("/files").multipart(form)).await?;
        valid_id(&file.id)?;
        Ok(file.id)
    }

    /// Delete the underlying provider file. This affects every store using it.
    pub async fn delete_vector_file(&self, id: &str) -> AiResult<()> {
        valid_id(id)?;
        deleted(self.request(Method::DELETE, &format!("/files/{id}"))).await
    }
}

impl OpenAiVectorStore {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub async fn attach(&self, file: &str, attributes: Map<String, Value>) -> AiResult<VectorFile> {
        valid_id(file)?;
        validate_attributes(&attributes)?;
        decoded(
            self.request(Method::POST, "/files")
                .json(&json!({"file_id":file,"attributes":attributes})),
        )
        .await
    }

    /// Read whether the hosted index has finished ingesting a file.
    pub async fn file(&self, file: &str) -> AiResult<VectorFile> {
        valid_id(file)?;
        decoded(self.request(Method::GET, &format!("/files/{file}"))).await
    }

    /// Remove the file from this store. The underlying upload is retained.
    pub async fn detach(&self, file: &str) -> AiResult<()> {
        valid_id(file)?;
        deleted(self.request(Method::DELETE, &format!("/files/{file}"))).await
    }

    /// Delete the store after the application has confirmed its identity.
    pub async fn delete(self) -> AiResult<()> {
        deleted(self.request(Method::DELETE, "")).await
    }

    pub async fn search(&self, query: &str, max_results: u8) -> AiResult<Vec<VectorSearchHit>> {
        self.search_filtered(query, max_results, &Map::new()).await
    }

    /// Apply an AND of exact scalar file metadata matches.
    pub async fn search_filtered(
        &self,
        query: &str,
        max_results: u8,
        attributes: &Map<String, Value>,
    ) -> AiResult<Vec<VectorSearchHit>> {
        #[derive(Deserialize)]
        struct Hits {
            data: Vec<VectorSearchHit>,
        }
        validate_query(query, max_results, 50)?;
        let mut body = json!({"query":query,"max_num_results":max_results});
        if let Some(filters) = exact_filters(attributes)? {
            body["filters"] = filters;
        }
        let hits: Hits = decoded(self.request(Method::POST, "/search").json(&body)).await?;
        for hit in &hits.data {
            valid_id(&hit.file_id)?;
        }
        Ok(hits
            .data
            .into_iter()
            .take(usize::from(max_results))
            .collect())
    }

    /// Query the attached files with the provider's hosted `file_search`
    /// tool. Responses are not retained as provider-side conversation state.
    pub async fn answer(
        &self,
        model: &str,
        prompt: &str,
        max_results: u8,
    ) -> AiResult<FileSearchAnswer> {
        self.answer_filtered(model, prompt, max_results, &Map::new())
            .await
    }

    /// Scope one hosted answer to an AND of exact file metadata matches.
    pub async fn answer_filtered(
        &self,
        model: &str,
        prompt: &str,
        max_results: u8,
        attributes: &Map<String, Value>,
    ) -> AiResult<FileSearchAnswer> {
        validate_query(prompt, max_results, 50)?;
        if model.trim().is_empty() || model.len() > 256 {
            return Err(invalid("invalid file-search model"));
        }
        let mut tool = json!({"type":"file_search","vector_store_ids":[self.id],"max_num_results":max_results});
        if let Some(filters) = exact_filters(attributes)? {
            tool["filters"] = filters;
        }
        let body = json!({
            "model":model,"input":prompt,"store":false,
            "tools":[tool],
            "tool_choice":{"type":"file_search"},
        });
        let response: Value = decoded(self.provider.endpoint("/responses").json(&body)).await?;
        let output = response["output"]
            .as_array()
            .ok_or_else(|| invalid("missing file-search answer"))?;
        if response["status"] != "completed" {
            return Err(invalid("file-search response was incomplete"));
        }
        let mut text = String::new();
        let mut citations = Vec::new();
        for item in output
            .iter()
            .filter(|item| item["type"] == "message" && item["role"] == "assistant")
        {
            for content in item["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|content| content["type"] == "output_text")
            {
                if let Some(fragment) = content["text"].as_str() {
                    text.push_str(fragment);
                }
                for annotation in content["annotations"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|annotation| annotation["type"] == "file_citation")
                {
                    citations.push(serde_json::from_value(annotation.clone())?);
                }
            }
        }
        if text.trim().is_empty() {
            return Err(invalid("missing file-search answer text"));
        }
        Ok(FileSearchAnswer { text, citations })
    }

    fn request(&self, method: Method, suffix: &str) -> reqwest::RequestBuilder {
        self.provider
            .request(method, &format!("/vector_stores/{}{suffix}", self.id))
    }
}

pub(super) async fn decoded<T: serde::de::DeserializeOwned>(
    request: reqwest::RequestBuilder,
) -> AiResult<T> {
    decode_response(success(request).await?).await
}

pub(super) async fn success(request: reqwest::RequestBuilder) -> AiResult<reqwest::Response> {
    let response = request.send().await.map_err(reqwest::Error::without_url)?;
    let status = response.status();
    if !status.is_success() {
        return Err(AiError::Api {
            status: status.as_u16(),
            body: "provider rejected the file or vector-store operation".into(),
        });
    }
    Ok(response)
}

pub(super) async fn decode_response<T: serde::de::DeserializeOwned>(
    mut response: reqwest::Response,
) -> AiResult<T> {
    const LIMIT: usize = 8 * 1024 * 1024;
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)?
    {
        if chunk.len() > LIMIT - bytes.len() {
            return Err(invalid("file search response exceeds size limit"));
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| invalid("invalid file search response"))
}

async fn deleted(request: reqwest::RequestBuilder) -> AiResult<()> {
    #[derive(Deserialize)]
    struct Deletion {
        deleted: bool,
    }
    let result: Deletion = decoded(request).await?;
    if !result.deleted {
        return Err(invalid("provider did not confirm deletion"));
    }
    Ok(())
}

pub(super) fn validate_query(query: &str, results: u8, limit: u8) -> AiResult<()> {
    if query.trim().is_empty() || query.len() > 32_768 || !(1..=limit).contains(&results) {
        return Err(invalid("invalid file search query or limit"));
    }
    Ok(())
}

pub(super) fn valid_id(value: &str) -> AiResult<()> {
    if value.is_empty()
        || value.len() > 256
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
    {
        return Err(invalid("invalid provider file or store ID"));
    }
    Ok(())
}

fn exact_filters(attributes: &Map<String, Value>) -> AiResult<Option<Value>> {
    validate_attributes(attributes)?;
    let mut filters: Vec<Value> = attributes
        .iter()
        .map(|(key, value)| json!({"key":key,"type":"eq","value":value}))
        .collect();
    Ok(match filters.len() {
        0 => None,
        1 => filters.pop(),
        _ => Some(json!({"type":"and","filters":filters})),
    })
}

pub(super) fn validate_attributes(attributes: &Map<String, Value>) -> AiResult<()> {
    if attributes.len() > 16
        || attributes.iter().any(|(key, value)| {
            key.is_empty()
                || key.len() > 64
                || match value {
                    Value::Bool(_) | Value::Number(_) => false,
                    Value::String(text) => text.len() > 512,
                    _ => true,
                }
        })
    {
        return Err(invalid("invalid vector-store file attributes"));
    }
    Ok(())
}

fn invalid(message: &str) -> AiError {
    AiError::Serialization(message.to_owned())
}
