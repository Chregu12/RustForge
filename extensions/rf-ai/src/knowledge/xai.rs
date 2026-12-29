//! Grok collection search, with a separate management credential for ingestion.

use reqwest::{
    multipart::{Form, Part},
    Method,
};
use serde::Deserialize;
use serde_json::{json, Map, Value};

use super::openai::{decoded, success, valid_id, validate_query};
use super::{exact_filter, invalid, validate_file};
use crate::{AiResult, OpenAiProvider};

#[derive(Clone)]
pub struct XaiCollection {
    inference: OpenAiProvider,
    management: Option<OpenAiProvider>,
    id: String,
}

/// A citeable Grok search passage scoped to an application-authorized collection.
#[derive(Debug, Deserialize)]
pub struct XaiSearchHit {
    pub file_id: String,
    pub chunk_id: String,
    pub chunk_content: String,
    pub score: f64,
    pub collection_ids: Vec<String>,
    pub page_number: Option<u32>,
    #[serde(default)]
    pub fields: Map<String, Value>,
}

#[derive(Debug)]
pub struct XaiFileAnswer {
    pub text: String,
    pub file_ids: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct XaiDocument {
    pub status: String,
    file_metadata: XaiDocumentFile,
}

#[derive(Debug, Deserialize)]
struct XaiDocumentFile {
    file_id: String,
}

impl XaiDocument {
    pub fn file_id(&self) -> &str {
        &self.file_metadata.file_id
    }
}

impl XaiCollection {
    /// Bind a collection after the application's authorization check.
    pub fn new(api_key: impl Into<String>, collection_id: impl Into<String>) -> AiResult<Self> {
        let id = collection_id.into();
        valid_id(&id)?;
        if !id.starts_with("collection_") {
            return Err(invalid("invalid Grok collection ID"));
        }
        Ok(Self {
            inference: OpenAiProvider::try_new(api_key)
                .map_err(|_| invalid("invalid Grok transport"))?
                .with_base_url("https://api.grok.com/v1"),
            management: None,
            id,
        })
    }

    pub fn with_inference_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.inference = self.inference.with_base_url(endpoint);
        self
    }

    /// Management keys are distinct from inference keys and kept on a separate origin.
    pub fn with_management(mut self, key: impl Into<String>) -> AiResult<Self> {
        self.management = Some(
            OpenAiProvider::try_new(key)
                .map_err(|_| invalid("invalid Grok management transport"))?
                .with_base_url("https://management-api.x.ai/v1"),
        );
        Ok(self)
    }

    /// Override the trusted management endpoint, for example for loopback tests.
    pub fn with_management_endpoint(mut self, endpoint: impl Into<String>) -> AiResult<Self> {
        let provider = self
            .management
            .take()
            .ok_or_else(|| invalid("Grok management key is required"))?;
        self.management = Some(provider.with_base_url(endpoint));
        Ok(self)
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    /// Upload bytes with inference credentials. Attach the returned file ID separately.
    pub async fn upload_file(
        &self,
        name: &str,
        content_type: &str,
        bytes: Vec<u8>,
    ) -> AiResult<String> {
        validate_file(name, &bytes)?;
        if !matches!(
            content_type,
            "text/plain"
                | "text/markdown"
                | "text/csv"
                | "text/html"
                | "application/json"
                | "application/pdf"
        ) {
            return Err(invalid("unsupported Grok document MIME type"));
        }
        #[derive(Deserialize)]
        struct File {
            id: String,
        }
        let form = Form::new().part(
            "file",
            Part::bytes(bytes)
                .file_name(name.to_owned())
                .mime_str(content_type)?,
        );
        let file: File = decoded(self.inference.endpoint("/files").multipart(form)).await?;
        valid_file(&file.id)?;
        Ok(file.id)
    }

    /// Attach an application-authorized file to the bound collection with management credentials.
    pub async fn attach(&self, file: &str, fields: &Map<String, Value>) -> AiResult<()> {
        valid_file(file)?;
        exact_filter(fields)?;
        success(
            self.management()?
                .endpoint(&format!("/collections/{}/documents/{file}", self.id))
                .json(&json!({"fields":fields})),
        )
        .await?;
        Ok(())
    }

    pub async fn document(&self, file: &str) -> AiResult<XaiDocument> {
        valid_file(file)?;
        let document: XaiDocument = decoded(self.management()?.request(
            Method::GET,
            &format!("/collections/{}/documents/{file}", self.id),
        ))
        .await?;
        if document.file_id() != file {
            return Err(invalid("unexpected Grok document"));
        }
        Ok(document)
    }

    pub async fn detach(&self, file: &str) -> AiResult<()> {
        let management = self.management()?;
        valid_file(file)?;
        success(management.request(
            Method::DELETE,
            &format!("/collections/{}/documents/{file}", self.id),
        ))
        .await?;
        Ok(())
    }

    /// Search with an AND of exact scalar metadata predicates and return citeable passages.
    /// This endpoint supports metadata filters. Hosted responses use a different tool.
    pub async fn search_filtered(
        &self,
        query: &str,
        limit: u8,
        fields: &Map<String, Value>,
    ) -> AiResult<Vec<XaiSearchHit>> {
        validate_query(query, limit, 50)?;
        let mut body = json!({"query":query,"limit":limit,"source":{"collection_ids":[self.id]}});
        if let Some(filter) = exact_filter(fields)? {
            body["filter"] = json!(filter);
        }
        #[derive(Deserialize)]
        struct Matches {
            matches: Vec<XaiSearchHit>,
        }
        let result: Matches =
            decoded(self.inference.endpoint("/documents/search").json(&body)).await?;
        if result.matches.iter().any(|hit| {
            !hit.collection_ids.iter().any(|id| id == &self.id)
                || valid_id(&hit.file_id).is_err()
                || valid_id(&hit.chunk_id).is_err()
        }) {
            return Err(invalid(
                "Grok search returned a passage outside the bound collection",
            ));
        }
        Ok(result
            .matches
            .into_iter()
            .take(usize::from(limit))
            .collect())
    }

    /// Run the hosted Grok file-search tool on this collection.
    /// For metadata filters, use `search_filtered` and render its evidence directly.
    pub async fn answer(&self, model: &str, query: &str, limit: u8) -> AiResult<XaiFileAnswer> {
        validate_query(query, limit, 50)?;
        valid_id(model)?;
        let body = json!({
            "model":model,"input":[{"role":"user","content":query}],"store":false,
            "tools":[{"type":"file_search","vector_store_ids":[self.id],"max_num_results":limit}]
        });
        let response: Value = decoded(self.inference.endpoint("/responses").json(&body)).await?;
        if response["status"] != "completed" {
            return Err(invalid("Grok file search did not complete"));
        }
        let mut text = String::new();
        let mut file_ids = Vec::new();
        for output in response["output"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|item| item["type"] == "message" && item["role"] == "assistant")
        {
            for content in output["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|part| part["type"] == "output_text")
            {
                if let Some(part) = content["text"].as_str() {
                    text.push_str(part);
                }
                for annotation in content["annotations"].as_array().into_iter().flatten() {
                    let Some(url) = annotation["url"]
                        .as_str()
                        .filter(|url| url.starts_with("collections://"))
                    else {
                        continue;
                    };
                    let file = url
                        .strip_prefix(&format!("collections://{}/files/", self.id))
                        .ok_or_else(|| invalid("Grok citation belongs to another collection"))?;
                    valid_file(file)?;
                    if !file_ids.iter().any(|id| id == file) {
                        file_ids.push(file.to_owned());
                    }
                }
            }
        }
        if text.trim().is_empty() || file_ids.is_empty() {
            return Err(invalid("Grok returned no cited file search answer"));
        }
        Ok(XaiFileAnswer { text, file_ids })
    }

    fn management(&self) -> AiResult<&OpenAiProvider> {
        self.management
            .as_ref()
            .ok_or_else(|| invalid("Grok management key is required"))
    }
}

fn valid_file(file: &str) -> AiResult<()> {
    valid_id(file)?;
    if !file.starts_with("file_") {
        return Err(invalid("invalid Grok document file ID"));
    }
    Ok(())
}
