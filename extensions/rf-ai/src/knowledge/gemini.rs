//! Gemini File Search Stores and cited Interactions.

use reqwest::{Method, Url};
use serde::Deserialize;
use serde_json::{json, Map, Value};

use super::openai::{decoded, success, valid_id, validate_query};
use super::{exact_filter, invalid, validate_file};
use crate::{AiResult, GeminiProvider};

#[derive(Clone)]
pub struct GeminiFileSearchStore {
    provider: GeminiProvider,
    name: String,
}

#[derive(Debug, Deserialize)]
pub struct GeminiIngestion {
    pub name: String,
    #[serde(default)]
    pub done: bool,
    #[serde(rename = "response")]
    result: Option<GeminiIngestionResult>,
    error: Option<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiIngestionResult {
    document_name: Option<String>,
}

impl GeminiIngestion {
    pub fn document_name(&self) -> Option<&str> {
        self.result.as_ref()?.document_name.as_deref()
    }
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
pub struct GeminiFileCitation {
    pub file_name: String,
    pub source: Option<String>,
    pub document_uri: Option<String>,
    #[serde(default)]
    pub custom_metadata: Map<String, Value>,
}

#[derive(Debug)]
pub struct GeminiFileAnswer {
    pub text: String,
    pub citations: Vec<GeminiFileCitation>,
}

impl GeminiProvider {
    /// Bind a store already authorized by the host application.
    pub fn file_search_store(&self, name: impl Into<String>) -> AiResult<GeminiFileSearchStore> {
        let name = name.into();
        valid_id(
            name.strip_prefix("fileSearchStores/")
                .ok_or_else(|| invalid("invalid Gemini store resource"))?,
        )?;
        Ok(GeminiFileSearchStore {
            provider: self.clone(),
            name,
        })
    }

    pub async fn create_file_search_store(
        &self,
        display_name: &str,
    ) -> AiResult<GeminiFileSearchStore> {
        if display_name.trim().is_empty() || display_name.len() > 256 {
            return Err(invalid("invalid Gemini store display name"));
        }
        #[derive(Deserialize)]
        struct Store {
            name: String,
        }
        let store: Store = decoded(
            self.file_search_request(
                Method::POST,
                &crate::provider::protected_url(self.file_search_base(), "/fileSearchStores"),
            )
            .json(&json!({"displayName":display_name})),
        )
        .await?;
        self.file_search_store(store.name)
    }
}

impl GeminiFileSearchStore {
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Start asynchronous indexing of an application-provided document.
    pub async fn upload(
        &self,
        name: &str,
        mime_type: &str,
        bytes: Vec<u8>,
        attributes: &Map<String, Value>,
    ) -> AiResult<GeminiIngestion> {
        validate_file(name, &bytes)?;
        if !matches!(
            mime_type,
            "text/plain" | "text/markdown" | "text/csv" | "application/pdf" | "application/json"
        ) {
            return Err(invalid("unsupported Gemini file search MIME type"));
        }
        exact_filter(attributes)?;
        let metadata = attributes
            .iter()
            .map(|(key, value)| match value {
                Value::String(_) => Ok(json!({"key":key,"stringValue":value})),
                Value::Number(_) => Ok(json!({"key":key,"numericValue":value})),
                _ => Err(invalid(
                    "Gemini metadata supports string and numeric values",
                )),
            })
            .collect::<AiResult<Vec<Value>>>()?;
        let base = self.provider.file_search_base().trim_end_matches('/');
        let origin = base
            .strip_suffix("/v1beta")
            .ok_or_else(|| invalid("Gemini upload base must end in /v1beta"))?;
        let start = crate::provider::protected_url(
            origin,
            &format!("/upload/v1beta/{}:uploadToFileSearchStore", self.name),
        );
        let initial = success(
            self.provider
                .file_search_request(Method::POST, &start)
                .header("x-goog-upload-protocol", "resumable")
                .header("x-goog-upload-command", "start")
                .header("x-goog-upload-header-content-length", bytes.len())
                .header("x-goog-upload-header-content-type", mime_type)
                .json(&json!({"displayName":name,"mimeType":mime_type,"customMetadata":metadata})),
        )
        .await?;
        let upload = initial
            .headers()
            .get("x-goog-upload-url")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| Url::parse(value).ok())
            .filter(|upload| {
                Url::parse(base).is_ok_and(|base| base.origin() == upload.origin())
                    && upload.username().is_empty()
                    && upload.password().is_none()
                    && upload.fragment().is_none()
            })
            .ok_or_else(|| invalid("invalid or cross-origin Gemini upload URL"))?;
        let operation: GeminiIngestion = decoded(
            self.provider
                .file_search_request(Method::POST, upload.as_str())
                .header("x-goog-upload-command", "upload, finalize")
                .header("x-goog-upload-offset", "0")
                .header("content-type", mime_type)
                .body(bytes),
        )
        .await?;
        self.check_operation(operation)
    }

    /// Poll an operation scoped to this store. No automatic polling or replay.
    pub async fn ingestion(&self, operation: &str) -> AiResult<GeminiIngestion> {
        self.valid_operation(operation)?;
        let endpoint = self.endpoint(&format!("/{operation}"));
        let result: GeminiIngestion =
            decoded(self.provider.file_search_request(Method::GET, &endpoint)).await?;
        if result.name != operation {
            return Err(invalid("unexpected Gemini ingestion operation"));
        }
        self.check_operation(result)
    }

    fn valid_operation(&self, name: &str) -> AiResult<()> {
        let rest = name
            .strip_prefix(&format!("{}/", self.name))
            .ok_or_else(|| invalid("Gemini operation belongs to another store"))?;
        valid_id(
            rest.strip_prefix("upload/operations/")
                .or_else(|| rest.strip_prefix("operations/"))
                .ok_or_else(|| invalid("invalid Gemini operation resource"))?,
        )
    }

    fn check_operation(&self, result: GeminiIngestion) -> AiResult<GeminiIngestion> {
        self.valid_operation(&result.name)?;
        if result.error.is_some() {
            return Err(invalid("Gemini file ingestion failed"));
        }
        if let Some(name) = result.document_name() {
            valid_id(
                name.strip_prefix(&format!("{}/documents/", self.name))
                    .ok_or_else(|| invalid("Gemini document belongs to another store"))?,
            )?;
        }
        Ok(result)
    }

    /// Run a hosted query with exact metadata predicates and collect file citations.
    pub async fn answer_filtered(
        &self,
        model: &str,
        query: &str,
        attributes: &Map<String, Value>,
    ) -> AiResult<GeminiFileAnswer> {
        validate_query(query, 1, 1)?;
        valid_id(model)?;
        let mut tool = json!({"type":"file_search","file_search_store_names":[self.name]});
        if let Some(filter) = exact_filter(attributes)? {
            tool["metadata_filter"] = json!(filter);
        }
        let body = json!({"model":model,"input":[{"type":"text","text":query}],"tools":[tool],"store":false});
        let response: Value = decoded(
            self.provider
                .file_search_request(Method::POST, &self.endpoint("/interactions"))
                .header("api-revision", "2026-05-20")
                .json(&body),
        )
        .await?;
        if response["status"] != "completed" {
            return Err(invalid("Gemini file search did not complete"));
        }
        let mut text = String::new();
        let mut citations = Vec::new();
        for step in response["steps"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|step| step["type"] == "model_output")
        {
            for content in step["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|part| part["type"] == "text")
            {
                if let Some(part) = content["text"].as_str() {
                    text.push_str(part);
                }
                for annotation in content["annotations"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|entry| entry["type"] == "file_citation")
                {
                    let citation: GeminiFileCitation =
                        serde_json::from_value(annotation.clone())
                            .map_err(|_| invalid("invalid Gemini file citation"))?;
                    if citation.document_uri.as_deref().is_some_and(|document| {
                        document.starts_with("fileSearchStores/")
                            && !document.starts_with(&format!("{}/documents/", self.name))
                    }) {
                        return Err(invalid("Gemini citation belongs to another store"));
                    }
                    citations.push(citation);
                }
            }
        }
        if text.trim().is_empty() || citations.is_empty() {
            return Err(invalid("Gemini returned no cited file search answer"));
        }
        Ok(GeminiFileAnswer { text, citations })
    }

    pub async fn delete_document(&self, document: &str) -> AiResult<()> {
        valid_id(document)?;
        success(self.provider.file_search_request(
            Method::DELETE,
            &self.endpoint(&format!("/{}/documents/{document}", self.name)),
        ))
        .await?;
        Ok(())
    }

    fn endpoint(&self, suffix: &str) -> String {
        crate::provider::protected_url(self.provider.file_search_base(), suffix)
    }
}
