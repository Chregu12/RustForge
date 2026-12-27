//! Storage trait definition

use crate::StorageError;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use std::time::Duration;

/// A short-lived upload grant. The client must send a PUT and preserve these headers.
pub struct TemporaryUpload {
    pub url: String,
    pub headers: axum::http::HeaderMap,
}

/// Storage backend trait
#[async_trait]
pub trait Storage: Send + Sync {
    /// Store file at path with contents
    async fn put(&self, path: &str, contents: Vec<u8>) -> Result<(), StorageError>;

    /// Publish only if absent. `Some(true)` means created and `Some(false)`
    /// means the object already exists. `None` reports an unsupported primitive
    /// and leaves storage untouched.
    async fn put_if_absent(
        &self,
        _path: &str,
        _contents: Vec<u8>,
    ) -> Result<Option<bool>, StorageError> {
        Ok(None)
    }

    /// Store an object and attach media type metadata when the disk supports it.
    async fn put_with_content_type(
        &self,
        path: &str,
        contents: Vec<u8>,
        content_type: &str,
    ) -> Result<(), StorageError> {
        let _ = content_type;
        self.put(path, contents).await
    }

    /// Read at most `limit` bytes into memory. A larger object returns
    /// [StorageError::ReadLimit]. Drivers must enforce the limit while
    /// reading, even if the object's metadata advertised a smaller size.
    async fn get_bounded(&self, _path: &str, _limit: usize) -> Result<Vec<u8>, StorageError> {
        Err(StorageError::BoundedReadUnsupported)
    }

    /// Get file contents
    async fn get(&self, path: &str) -> Result<Vec<u8>, StorageError>;

    /// Delete file
    async fn delete(&self, path: &str) -> Result<(), StorageError>;

    /// Check if file exists
    async fn exists(&self, path: &str) -> Result<bool, StorageError>;

    /// Get file size in bytes
    async fn size(&self, path: &str) -> Result<u64, StorageError>;

    /// List files in directory (with prefix)
    async fn list(&self, path: &str) -> Result<Vec<String>, StorageError>;

    /// Get public URL for file
    fn url(&self, path: &str) -> String;

    /// Get last modified time (optional, returns None if not supported)
    async fn last_modified(&self, path: &str) -> Result<Option<DateTime<Utc>>, StorageError> {
        // Default implementation returns None
        let _ = path;
        Ok(None)
    }

    /// Generate temporary URL with expiration (optional, returns None if not supported)
    async fn temporary_url(
        &self,
        path: &str,
        expires_in: Duration,
    ) -> Result<Option<String>, StorageError> {
        // Default implementation returns None
        let _ = (path, expires_in);
        Ok(None)
    }

    /// Generate a direct-upload grant when supported by the disk.
    async fn temporary_upload_url(
        &self,
        _path: &str,
        _expires_in: Duration,
        _content_type: Option<&str>,
    ) -> Result<Option<TemporaryUpload>, StorageError> {
        Ok(None)
    }

    /// Copy file
    async fn copy(&self, from: &str, to: &str) -> Result<(), StorageError> {
        let contents = self.get(from).await?;
        self.put(to, contents).await
    }

    /// Move file
    async fn move_file(&self, from: &str, to: &str) -> Result<(), StorageError> {
        self.copy(from, to).await?;
        self.delete(from).await
    }
}
