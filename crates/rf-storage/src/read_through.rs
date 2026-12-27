use crate::{Storage, StorageError, StorageResult, TemporaryUpload};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use std::{io::ErrorKind, sync::Arc, time::Duration};

/// Read from a fallback disk and conditionally copy small objects to the primary.
/// Writes, deletion, listing, and upload grants use the primary.
pub struct ReadThroughStorage {
    primary: Arc<dyn Storage>,
    fallback: Arc<dyn Storage>,
    warm_limit: usize,
    recover_io: bool,
    require_promotion: bool,
}

impl ReadThroughStorage {
    pub fn new(primary: Arc<dyn Storage>, fallback: Arc<dyn Storage>, warm_limit: usize) -> Self {
        Self {
            primary,
            fallback,
            warm_limit,
            recover_io: false,
            require_promotion: false,
        }
    }

    /// Also use the secondary for explicitly recognized unavailable I/O errors.
    pub fn with_read_failover(mut self) -> Self {
        self.recover_io = true;
        self
    }

    /// Report an unsuccessful promotion when the object is within the copy budget.
    pub fn with_required_promotion(mut self) -> Self {
        self.require_promotion = true;
        self
    }

    fn should_read_secondary(&self, error: &StorageError) -> bool {
        match error {
            StorageError::FileNotFound(_) => true,
            StorageError::IoError(error) => {
                error.kind() == ErrorKind::NotFound
                    || (self.recover_io
                        && matches!(
                            error.kind(),
                            ErrorKind::ConnectionAborted
                                | ErrorKind::ConnectionRefused
                                | ErrorKind::ConnectionReset
                                | ErrorKind::NotConnected
                                | ErrorKind::TimedOut
                                | ErrorKind::BrokenPipe
                        ))
            }
            _ => false,
        }
    }

    async fn warm(&self, path: &str, bytes: &[u8]) -> StorageResult<()> {
        if self.warm_limit != 0 && bytes.len() <= self.warm_limit {
            match self.primary.put_if_absent(path, bytes.to_vec()).await {
                Ok(None) if self.require_promotion => {
                    return Err(StorageError::Other(
                        "The primary disk does not support atomic promotion".into(),
                    ))
                }
                Err(error) if self.require_promotion => return Err(error),
                Err(_) => tracing::warn!("Could not warm the primary storage disk"),
                Ok(_) => {}
            }
        }
        Ok(())
    }
}

#[async_trait]
impl Storage for ReadThroughStorage {
    async fn put(&self, path: &str, contents: Vec<u8>) -> StorageResult<()> {
        self.primary.put(path, contents).await
    }

    async fn put_if_absent(&self, path: &str, contents: Vec<u8>) -> StorageResult<Option<bool>> {
        self.primary.put_if_absent(path, contents).await
    }

    async fn put_with_content_type(
        &self,
        path: &str,
        contents: Vec<u8>,
        content_type: &str,
    ) -> StorageResult<()> {
        self.primary
            .put_with_content_type(path, contents, content_type)
            .await
    }

    async fn get(&self, path: &str) -> StorageResult<Vec<u8>> {
        match self.primary.get(path).await {
            Err(error) if self.should_read_secondary(&error) => {
                if self.warm_limit == 0 {
                    return self.fallback.get(path).await;
                }
                let bytes = match self.fallback.get_bounded(path, self.warm_limit).await {
                    Err(StorageError::ReadLimit { .. } | StorageError::BoundedReadUnsupported) => {
                        return self.fallback.get(path).await;
                    }
                    result => result?,
                };
                self.warm(path, &bytes).await?;
                Ok(bytes)
            }
            result => result,
        }
    }

    async fn get_bounded(&self, path: &str, limit: usize) -> StorageResult<Vec<u8>> {
        match self.primary.get_bounded(path, limit).await {
            Err(error) if self.should_read_secondary(&error) => {
                let bytes = self.fallback.get_bounded(path, limit).await?;
                self.warm(path, &bytes).await?;
                Ok(bytes)
            }
            result => result,
        }
    }

    async fn delete(&self, path: &str) -> StorageResult<()> {
        self.primary.delete(path).await
    }

    async fn exists(&self, path: &str) -> StorageResult<bool> {
        match self.primary.exists(path).await {
            Ok(false) => self.fallback.exists(path).await,
            Err(error) if self.should_read_secondary(&error) => self.fallback.exists(path).await,
            result => result,
        }
    }

    async fn size(&self, path: &str) -> StorageResult<u64> {
        match self.primary.size(path).await {
            Err(error) if self.should_read_secondary(&error) => self.fallback.size(path).await,
            result => result,
        }
    }

    async fn list(&self, path: &str) -> StorageResult<Vec<String>> {
        self.primary.list(path).await
    }

    fn url(&self, path: &str) -> String {
        self.primary.url(path)
    }

    async fn last_modified(&self, path: &str) -> StorageResult<Option<DateTime<Utc>>> {
        match self.primary.last_modified(path).await {
            Err(error) if self.should_read_secondary(&error) => {
                self.fallback.last_modified(path).await
            }
            Ok(None) => match self.primary.exists(path).await {
                Ok(true) => Ok(None),
                Ok(false) => self.fallback.last_modified(path).await,
                Err(error) if self.should_read_secondary(&error) => {
                    self.fallback.last_modified(path).await
                }
                Err(error) => Err(error),
            },
            result => result,
        }
    }

    async fn temporary_url(
        &self,
        path: &str,
        expires_in: Duration,
    ) -> StorageResult<Option<String>> {
        self.primary.temporary_url(path, expires_in).await
    }

    async fn temporary_upload_url(
        &self,
        path: &str,
        expires_in: Duration,
        content_type: Option<&str>,
    ) -> StorageResult<Option<TemporaryUpload>> {
        self.primary
            .temporary_upload_url(path, expires_in, content_type)
            .await
    }

    async fn copy(&self, from: &str, to: &str) -> StorageResult<()> {
        self.primary.copy(from, to).await
    }

    async fn move_file(&self, from: &str, to: &str) -> StorageResult<()> {
        self.primary.move_file(from, to).await
    }
}
