//! HTTP response wrapper

use crate::ClientError;
use reqwest::StatusCode;
use serde::de::DeserializeOwned;
use std::fmt;

/// Response wrapper
pub struct Response {
    inner: reqwest::Response,
    limit: usize,
}

impl Response {
    pub(crate) fn new(inner: reqwest::Response, limit: usize) -> Self {
        Self { inner, limit }
    }

    pub fn status(&self) -> StatusCode {
        self.inner.status()
    }

    pub fn is_success(&self) -> bool {
        self.inner.status().is_success()
    }

    pub fn is_client_error(&self) -> bool {
        self.inner.status().is_client_error()
    }

    pub fn is_server_error(&self) -> bool {
        self.inner.status().is_server_error()
    }

    pub fn headers(&self) -> &reqwest::header::HeaderMap {
        self.inner.headers()
    }

    pub async fn text(self) -> anyhow::Result<String> {
        // Retain reqwest's charset and BOM handling on the bounded bytes.
        let content_type = self.headers().get(http::header::CONTENT_TYPE).cloned();
        let mut body = http::Response::new(self.bytes().await?);
        if let Some(value) = content_type {
            body.headers_mut().insert(http::header::CONTENT_TYPE, value);
        }
        reqwest::Response::from(body)
            .text()
            .await
            .map_err(|_| ClientError::ResponseBody.into())
    }

    /// Read to completion, rejecting an oversized body before buffering it.
    /// Count actual chunks even for compressed responses or unknown lengths.
    pub async fn bytes(mut self) -> anyhow::Result<Vec<u8>> {
        let limit = self.limit;
        if self
            .inner
            .content_length()
            .is_some_and(|len| len > limit as u64)
        {
            return Err(ClientError::ResponseTooLarge { limit }.into());
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = self
            .inner
            .chunk()
            .await
            .map_err(|_| ClientError::ResponseBody)?
        {
            if chunk.len() > limit - bytes.len() {
                return Err(ClientError::ResponseTooLarge { limit }.into());
            }
            bytes
                .try_reserve(chunk.len())
                .map_err(|_| ClientError::ResponseBody)?;
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }

    pub async fn json<T: DeserializeOwned>(self) -> anyhow::Result<T> {
        serde_json::from_slice(&self.bytes().await?).map_err(|_| ClientError::Decode.into())
    }

    pub fn error_for_status(self) -> anyhow::Result<Self> {
        let status = self.status();
        if status.is_client_error() || status.is_server_error() {
            return Err(ClientError::Status(status).into());
        }
        Ok(self)
    }
}

impl fmt::Debug for Response {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Response")
            .field("status", &self.status())
            .finish_non_exhaustive()
    }
}
