//! Local filesystem storage backend

use crate::{local_path, Storage, StorageError};
use async_trait::async_trait;
use std::path::{Path, PathBuf};
use tokio::{fs, io::AsyncReadExt};

/// Local filesystem storage
///
/// Stores files in the local filesystem with path security.
///
/// # Example
///
/// ```no_run
/// use rf_storage::{LocalStorage, Storage};
///
/// # async fn example() -> Result<(), Box<dyn std::error::Error>> {
/// let storage = LocalStorage::new("./storage", "http://localhost:3000").await?;
///
/// storage.put("documents/test.pdf", b"PDF content".to_vec()).await?;
/// let url = storage.url("documents/test.pdf");
/// # Ok(())
/// # }
/// ```
pub struct LocalStorage {
    root: PathBuf,
    public_url: String,
    pub(crate) signed_uploads: Option<crate::local_upload::LocalUploads>,
}

impl LocalStorage {
    /// Create new local storage
    ///
    /// # Arguments
    ///
    /// * `root` - Root directory for file storage
    /// * `public_url` - Base URL for public file access
    pub async fn new(
        root: impl AsRef<Path>,
        public_url: impl Into<String>,
    ) -> Result<Self, StorageError> {
        let root = PathBuf::from(root.as_ref());

        // Create root directory if it doesn't exist
        if !root.exists() {
            fs::create_dir_all(&root).await?;
        }

        Ok(Self {
            root,
            public_url: public_url.into(),
            signed_uploads: None,
        })
    }

    /// Open one named disk below an application-controlled storage root.
    /// Keep the disk itself a real directory and resolve its keys relative to
    /// that directory so a link cannot cross into a sibling disk.
    pub async fn disk(
        root: impl AsRef<Path>,
        name: &str,
        public_url: impl Into<String>,
    ) -> Result<Self, StorageError> {
        if name.is_empty()
            || !name
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
        {
            return Err(StorageError::InvalidPath("Invalid disk name".into()));
        }
        local_path::validate_windows_name(name)?;
        let root = root.as_ref().join(name);
        match fs::symlink_metadata(&root).await {
            Ok(meta) if local_path::is_link(&meta) || !meta.is_dir() => {
                return Err(StorageError::InvalidPath("Invalid disk directory".into()));
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir_all(&root).await?;
            }
            Err(err) => return Err(err.into()),
        }
        Ok(Self {
            root,
            public_url: public_url.into(),
            signed_uploads: None,
        })
    }

    pub(crate) async fn publish_if_absent(
        &self,
        path: &str,
        contents: Vec<u8>,
    ) -> Result<bool, StorageError> {
        self.publish(path, contents, false).await
    }

    async fn publish(
        &self,
        path: &str,
        contents: Vec<u8>,
        overwrite: bool,
    ) -> Result<bool, StorageError> {
        let root = self.root.clone();
        let key = path.to_owned();
        tokio::task::spawn_blocking(move || {
            use std::io::{ErrorKind, Write};
            let path = local_path::resolve(&root, &key)?;
            let parent = path
                .parent()
                .ok_or_else(|| StorageError::InvalidPath("Invalid storage parent".into()))?;
            std::fs::create_dir_all(parent)?;
            let mut staged = tempfile::NamedTempFile::new_in(parent)?;
            staged.as_file_mut().write_all(&contents)?;
            staged.as_file().sync_all()?;
            if overwrite {
                staged.persist(path).map_err(|error| error.error)?;
                return Ok(true);
            }
            match staged.persist_noclobber(path) {
                Ok(_) => Ok(true),
                Err(error) if error.error.kind() == ErrorKind::AlreadyExists => Ok(false),
                Err(error) => Err(error.error.into()),
            }
        })
        .await
        .map_err(|_| StorageError::Other("Local upload publication stopped".into()))?
    }

    async fn resolve_path(&self, path: &str) -> Result<PathBuf, StorageError> {
        let root = self.root.clone();
        let key = path.to_owned();
        tokio::task::spawn_blocking(move || local_path::resolve(&root, &key))
            .await
            .map_err(|error| StorageError::Other(format!("Storage path task failed: {error}")))?
    }
}

#[async_trait]
impl Storage for LocalStorage {
    async fn put_if_absent(
        &self,
        path: &str,
        contents: Vec<u8>,
    ) -> Result<Option<bool>, StorageError> {
        self.publish_if_absent(path, contents).await.map(Some)
    }
    async fn temporary_upload_url(
        &self,
        path: &str,
        expires_in: std::time::Duration,
        content_type: Option<&str>,
    ) -> Result<Option<crate::TemporaryUpload>, StorageError> {
        self.signed_uploads
            .as_ref()
            .map(|config| config.sign(path, expires_in, content_type))
            .transpose()
    }

    async fn put(&self, path: &str, contents: Vec<u8>) -> Result<(), StorageError> {
        self.publish(path, contents, true).await?;
        Ok(())
    }

    async fn get(&self, path: &str) -> Result<Vec<u8>, StorageError> {
        let full_path = self.resolve_path(path).await?;
        fs::read(&full_path).await.map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                StorageError::FileNotFound(path.to_owned())
            } else {
                error.into()
            }
        })
    }

    async fn get_bounded(&self, path: &str, limit: usize) -> Result<Vec<u8>, StorageError> {
        let full_path = self.resolve_path(path).await?;
        let file = fs::File::open(&full_path).await.map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                StorageError::FileNotFound(path.to_owned())
            } else {
                error.into()
            }
        })?;
        if file.metadata().await?.len() > limit as u64 {
            return Err(StorageError::ReadLimit { limit });
        }
        let mut contents = Vec::new();
        file.take((limit as u64).saturating_add(1))
            .read_to_end(&mut contents)
            .await?;
        if contents.len() > limit {
            return Err(StorageError::ReadLimit { limit });
        }
        Ok(contents)
    }

    async fn delete(&self, path: &str) -> Result<(), StorageError> {
        let full_path = self.resolve_path(path).await?;

        if !full_path.exists() {
            return Err(StorageError::FileNotFound(path.into()));
        }

        fs::remove_file(&full_path).await?;

        tracing::debug!(path = %path, "File deleted from local storage");

        Ok(())
    }

    async fn exists(&self, path: &str) -> Result<bool, StorageError> {
        let full_path = self.resolve_path(path).await?;
        Ok(fs::try_exists(full_path).await?)
    }

    async fn size(&self, path: &str) -> Result<u64, StorageError> {
        let full_path = self.resolve_path(path).await?;

        let metadata = fs::metadata(&full_path).await.map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                StorageError::FileNotFound(path.to_owned())
            } else {
                error.into()
            }
        })?;
        Ok(metadata.len())
    }

    async fn last_modified(
        &self,
        path: &str,
    ) -> Result<Option<chrono::DateTime<chrono::Utc>>, StorageError> {
        let full_path = self.resolve_path(path).await?;
        let metadata = fs::metadata(full_path).await.map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                StorageError::FileNotFound(path.to_owned())
            } else {
                error.into()
            }
        })?;
        Ok(Some(metadata.modified()?.into()))
    }

    async fn list(&self, prefix: &str) -> Result<Vec<String>, StorageError> {
        let dir_path = self.resolve_path(prefix).await?;

        if !dir_path.exists() {
            return Ok(Vec::new());
        }

        let mut entries = Vec::new();
        let mut read_dir = fs::read_dir(&dir_path).await?;

        while let Some(entry) = read_dir.next_entry().await? {
            if !entry
                .metadata()
                .await
                .is_ok_and(|meta| !local_path::is_link(&meta))
            {
                continue;
            }
            if let Some(name) = entry.file_name().to_str() {
                let relative_path = format!("{}/{}", prefix.trim_end_matches('/'), name);
                entries.push(relative_path);
            }
        }

        Ok(entries)
    }

    fn url(&self, path: &str) -> String {
        format!(
            "{}/storage/{}",
            self.public_url.trim_end_matches('/'),
            path.trim_start_matches('/')
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn test_local_storage_put_get() {
        let dir = tempdir().unwrap();
        let storage = LocalStorage::new(dir.path(), "http://localhost:3000")
            .await
            .unwrap();

        storage
            .put("/docs/test..draft.txt", b"Hello, World!".to_vec())
            .await
            .unwrap();

        let contents = storage.get("docs/test..draft.txt").await.unwrap();
        assert_eq!(contents, b"Hello, World!");
    }

    #[tokio::test]
    async fn test_local_storage_exists() {
        let dir = tempdir().unwrap();
        let storage = LocalStorage::new(dir.path(), "http://localhost:3000")
            .await
            .unwrap();

        assert!(!storage.exists("test.txt").await.unwrap());

        storage.put("test.txt", b"content".to_vec()).await.unwrap();

        assert!(storage.exists("test.txt").await.unwrap());
    }

    #[tokio::test]
    async fn test_local_storage_delete() {
        let dir = tempdir().unwrap();
        let storage = LocalStorage::new(dir.path(), "http://localhost:3000")
            .await
            .unwrap();

        storage.put("test.txt", b"content".to_vec()).await.unwrap();
        assert!(storage.exists("test.txt").await.unwrap());

        storage.delete("test.txt").await.unwrap();
        assert!(!storage.exists("test.txt").await.unwrap());
    }

    #[tokio::test]
    async fn test_local_storage_size() {
        let dir = tempdir().unwrap();
        let storage = LocalStorage::new(dir.path(), "http://localhost:3000")
            .await
            .unwrap();

        storage.put("test.txt", b"Hello".to_vec()).await.unwrap();

        let size = storage.size("test.txt").await.unwrap();
        assert_eq!(size, 5);
    }

    #[tokio::test]
    async fn test_local_storage_list() {
        let dir = tempdir().unwrap();
        let storage = LocalStorage::new(dir.path(), "http://localhost:3000")
            .await
            .unwrap();

        storage.put("dir/file1.txt", b"1".to_vec()).await.unwrap();
        storage.put("dir/file2.txt", b"2".to_vec()).await.unwrap();

        let files = storage.list("dir").await.unwrap();
        assert_eq!(files.len(), 2);
    }

    #[tokio::test]
    async fn test_local_storage_path_traversal() {
        let dir = tempdir().unwrap();
        let storage = LocalStorage::new(dir.path(), "http://localhost:3000")
            .await
            .unwrap();

        // Attempt path traversal
        let result = storage.put("../etc/passwd", b"hack".to_vec()).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_local_storage_url() {
        let dir = tempdir().unwrap();
        let storage = LocalStorage::new(dir.path(), "https://example.com")
            .await
            .unwrap();

        let url = storage.url("documents/test.pdf");
        assert_eq!(url, "https://example.com/storage/documents/test.pdf");
    }

    #[tokio::test]
    async fn test_local_storage_nested_directories() {
        let dir = tempdir().unwrap();
        let storage = LocalStorage::new(dir.path(), "http://localhost:3000")
            .await
            .unwrap();

        // Create nested path
        storage
            .put("a/b/c/test.txt", b"nested".to_vec())
            .await
            .unwrap();

        let contents = storage.get("a/b/c/test.txt").await.unwrap();
        assert_eq!(contents, b"nested");
    }
}
