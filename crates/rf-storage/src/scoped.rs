use crate::{Storage, StorageError, StorageResult, TemporaryUpload};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use std::{sync::Arc, time::Duration};

/// Expose a prefix of a configured disk, optionally without write access.
pub struct ScopedStorage {
    disk: Arc<dyn Storage>,
    prefix: String,
    read_only: bool,
}

impl ScopedStorage {
    /// An empty prefix scopes operations to the entire disk.
    pub fn new(disk: Arc<dyn Storage>, prefix: &str) -> StorageResult<Self> {
        let prefix = relative(prefix)?;
        Ok(Self {
            disk,
            prefix: if prefix.is_empty() {
                String::new()
            } else {
                format!("{prefix}/")
            },
            read_only: false,
        })
    }

    /// Disable mutations and temporary upload grants on this handle.
    pub fn read_only(mut self) -> Self {
        self.read_only = true;
        self
    }

    fn key(&self, key: &str) -> StorageResult<String> {
        Ok(format!("{}{}", self.prefix, relative(key)?))
    }

    fn require_write(&self) -> StorageResult<()> {
        if self.read_only {
            Err(StorageError::Other("Storage scope is read-only".into()))
        } else {
            Ok(())
        }
    }
}

fn relative(key: &str) -> StorageResult<&str> {
    if key.starts_with('/') {
        return Err(StorageError::InvalidPath(
            "Invalid scoped storage key".into(),
        ));
    }
    let key = key.trim_end_matches('/');
    if key.contains(['\\', ':'])
        || key.chars().any(char::is_control)
        || (!key.is_empty() && key.split('/').any(|part| matches!(part, "" | "." | "..")))
    {
        return Err(StorageError::InvalidPath(
            "Invalid scoped storage key".into(),
        ));
    }
    Ok(key)
}

#[async_trait]
impl Storage for ScopedStorage {
    async fn put_if_absent(&self, path: &str, contents: Vec<u8>) -> StorageResult<Option<bool>> {
        self.require_write()?;
        self.disk.put_if_absent(&self.key(path)?, contents).await
    }
    async fn put(&self, path: &str, contents: Vec<u8>) -> StorageResult<()> {
        self.require_write()?;
        self.disk.put(&self.key(path)?, contents).await
    }

    async fn put_with_content_type(
        &self,
        path: &str,
        contents: Vec<u8>,
        content_type: &str,
    ) -> StorageResult<()> {
        self.require_write()?;
        self.disk
            .put_with_content_type(&self.key(path)?, contents, content_type)
            .await
    }

    async fn get_bounded(&self, path: &str, limit: usize) -> StorageResult<Vec<u8>> {
        self.disk.get_bounded(&self.key(path)?, limit).await
    }

    async fn get(&self, path: &str) -> StorageResult<Vec<u8>> {
        self.disk.get(&self.key(path)?).await
    }

    async fn delete(&self, path: &str) -> StorageResult<()> {
        self.require_write()?;
        self.disk.delete(&self.key(path)?).await
    }

    async fn exists(&self, path: &str) -> StorageResult<bool> {
        self.disk.exists(&self.key(path)?).await
    }

    async fn size(&self, path: &str) -> StorageResult<u64> {
        self.disk.size(&self.key(path)?).await
    }

    async fn list(&self, path: &str) -> StorageResult<Vec<String>> {
        Ok(self
            .disk
            .list(&self.key(path)?)
            .await?
            .into_iter()
            .filter_map(|key| {
                let key = key
                    .strip_prefix('/')
                    .unwrap_or(&key)
                    .strip_prefix(&self.prefix)?;
                relative(key).ok().map(str::to_owned)
            })
            .collect())
    }

    /// Return an empty URL for invalid keys or unescaped URL delimiters.
    fn url(&self, path: &str) -> String {
        if path.contains(['%', '#', '?']) || self.prefix.contains(['%', '#', '?']) {
            return String::new();
        }
        self.key(path)
            .map(|key| self.disk.url(&key))
            .unwrap_or_default()
    }

    async fn last_modified(&self, path: &str) -> StorageResult<Option<DateTime<Utc>>> {
        self.disk.last_modified(&self.key(path)?).await
    }

    async fn temporary_url(
        &self,
        path: &str,
        expires_in: Duration,
    ) -> StorageResult<Option<String>> {
        self.disk.temporary_url(&self.key(path)?, expires_in).await
    }

    async fn temporary_upload_url(
        &self,
        path: &str,
        expires_in: Duration,
        content_type: Option<&str>,
    ) -> StorageResult<Option<TemporaryUpload>> {
        self.require_write()?;
        self.disk
            .temporary_upload_url(&self.key(path)?, expires_in, content_type)
            .await
    }

    async fn copy(&self, from: &str, to: &str) -> StorageResult<()> {
        self.require_write()?;
        self.disk.copy(&self.key(from)?, &self.key(to)?).await
    }

    async fn move_file(&self, from: &str, to: &str) -> StorageResult<()> {
        self.require_write()?;
        self.disk.move_file(&self.key(from)?, &self.key(to)?).await
    }
}
