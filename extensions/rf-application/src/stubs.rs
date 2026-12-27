//! Stub implementations for types that were in rf-infra
//! These provide default in-memory implementations for development

use async_trait::async_trait;
use rf_plugins::{
    ArtifactPort, CachePort, CommandError, DomainEvent, EventPort, MigrationPort, MigrationRun,
    QueueJob, QueuePort, SeedPort, SeedRun, StoragePort, StoredFile,
};
use rf_storage::{LocalStorage, Storage};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

// ============================================================================
// Storage
// ============================================================================

/// Storage configuration
#[derive(Clone, Debug)]
pub struct StorageConfig {
    pub default_disk: String,
    pub base_path: PathBuf,
}

impl StorageConfig {
    pub fn from_env() -> Self {
        Self {
            default_disk: std::env::var("STORAGE_DISK").unwrap_or_else(|_| "local".into()),
            base_path: std::env::var("STORAGE_PATH")
                .map(PathBuf::from)
                .unwrap_or_else(|_| PathBuf::from("./storage")),
        }
    }
}

/// Storage manager
pub struct StorageManager {
    config: StorageConfig,
}

impl StorageManager {
    pub fn new(config: StorageConfig) -> Result<Self, String> {
        Ok(Self { config })
    }

    pub fn base_path(&self) -> &PathBuf {
        &self.config.base_path
    }

    pub fn default_disk(&self) -> &str {
        &self.config.default_disk
    }
}

/// File storage adapter
pub struct FileStorageAdapter {
    manager: Arc<StorageManager>,
}

impl FileStorageAdapter {
    pub fn new(manager: Arc<StorageManager>) -> Self {
        Self { manager }
    }

    async fn backend(&self, disk: &str, path: &str) -> Result<LocalStorage, CommandError> {
        if path.is_empty()
            || path
                .chars()
                .any(|c| c.is_control() || matches!(c, '\\' | ':'))
            || path.split('/').any(|s| matches!(s, "" | "." | ".."))
        {
            return Err(CommandError::Message("Invalid storage key".into()));
        }
        LocalStorage::disk(self.manager.base_path(), disk, "")
            .await
            .map_err(storage_error)
    }
}

fn storage_error(err: rf_storage::StorageError) -> CommandError {
    CommandError::Message(format!("Storage error: {err}"))
}

#[async_trait]
impl StoragePort for FileStorageAdapter {
    async fn put(
        &self,
        disk: &str,
        path: &str,
        contents: Vec<u8>,
    ) -> Result<StoredFile, CommandError> {
        let size = contents.len() as u64;
        self.backend(disk, path)
            .await?
            .put(path, contents)
            .await
            .map_err(storage_error)?;
        Ok(StoredFile {
            disk: disk.to_string(),
            path: path.to_string(),
            size,
            url: None,
        })
    }

    async fn get(&self, disk: &str, path: &str) -> Result<Vec<u8>, CommandError> {
        self.backend(disk, path)
            .await?
            .get(path)
            .await
            .map_err(storage_error)
    }

    async fn delete(&self, disk: &str, path: &str) -> Result<(), CommandError> {
        self.backend(disk, path)
            .await?
            .delete(path)
            .await
            .map_err(storage_error)
    }

    async fn exists(&self, disk: &str, path: &str) -> Result<bool, CommandError> {
        self.backend(disk, path)
            .await?
            .exists(path)
            .await
            .map_err(storage_error)
    }

    async fn url(&self, disk: &str, path: &str) -> Result<String, CommandError> {
        use std::fmt::Write;
        self.backend(disk, path).await?;
        let mut url = format!("/storage/{disk}/");
        for byte in path.bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~') {
                url.push(char::from(byte));
            } else {
                write!(&mut url, "%{byte:02X}").expect("writing to a String cannot fail");
            }
        }
        Ok(url)
    }
}

#[cfg(test)]
mod file_tests {
    use super::*;

    fn adapter(base: &std::path::Path) -> FileStorageAdapter {
        FileStorageAdapter::new(Arc::new(
            StorageManager::new(StorageConfig {
                base_path: base.into(),
                default_disk: "local".into(),
            })
            .unwrap(),
        ))
    }

    #[tokio::test]
    async fn local_disks_keep_contents_separate_and_encode_urls() {
        let dir = tempfile::tempdir().unwrap();
        let files = adapter(dir.path());
        let key = "files/Grün #1%.txt";
        let stored = files.put("public", key, b"green".to_vec()).await.unwrap();
        assert_eq!(stored.size, 5);
        assert_eq!(files.get("public", key).await.unwrap(), b"green");
        assert!(!files.exists("private", key).await.unwrap());
        assert_eq!(
            files.url("public", key).await.unwrap(),
            "/storage/public/files/Gr%C3%BCn%20%231%25.txt"
        );
        files.delete("public", key).await.unwrap();
        assert!(!files.exists("public", key).await.unwrap());
    }

    #[tokio::test]
    async fn invalid_disks_and_keys_are_rejected_on_every_operation() {
        let dir = tempfile::tempdir().unwrap();
        let files = adapter(dir.path());
        for (disk, path) in [
            ("", "x"),
            ("..", "x"),
            ("public/other", "x"),
            ("NUL", "x"),
            ("public", "../private/x"),
            ("public", "dir/../x"),
            ("public", r"dir\..\x"),
            ("public", "C:/x"),
            ("public", "/x"),
            ("public", "./x"),
            ("public", ""),
        ] {
            assert!(files.put(disk, path, vec![]).await.is_err());
            assert!(files.get(disk, path).await.is_err());
            assert!(files.exists(disk, path).await.is_err());
            assert!(files.delete(disk, path).await.is_err());
            assert!(files.url(disk, path).await.is_err());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn disk_and_child_links_cannot_cross_disk_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let files = adapter(dir.path());
        files
            .put("private", "key", b"secret".to_vec())
            .await
            .unwrap();
        let private = dir.path().join("private");
        std::os::unix::fs::symlink(&private, dir.path().join("linked")).unwrap();
        std::fs::create_dir(dir.path().join("public")).unwrap();
        std::os::unix::fs::symlink(private, dir.path().join("public/child")).unwrap();
        for (disk, key) in [("linked", "key"), ("public", "child/key")] {
            assert!(files.get(disk, key).await.is_err());
            assert!(files.put(disk, key, vec![]).await.is_err());
            assert!(files.delete(disk, key).await.is_err());
        }
        assert_eq!(files.get("private", "key").await.unwrap(), b"secret");
    }
}

// ============================================================================
// Validation
// ============================================================================

/// Default implementation of the JSON validation rule contract.
#[derive(Default)]
pub struct SimpleValidationService;

#[path = "simple_validation.rs"]
mod simple_validation;

// ============================================================================
// Cache
// ============================================================================

/// In-memory cache store
#[derive(Default)]
pub struct InMemoryCacheStore {
    data: RwLock<HashMap<String, Value>>,
}

#[async_trait]
impl CachePort for InMemoryCacheStore {
    async fn get(&self, key: &str) -> Result<Option<Value>, CommandError> {
        let data = self
            .data
            .read()
            .map_err(|e| CommandError::Message(format!("Cache error: {}", e)))?;
        Ok(data.get(key).cloned())
    }

    async fn put(
        &self,
        key: &str,
        value: Value,
        _ttl: Option<Duration>,
    ) -> Result<(), CommandError> {
        let mut data = self
            .data
            .write()
            .map_err(|e| CommandError::Message(format!("Cache error: {}", e)))?;
        data.insert(key.to_string(), value);
        Ok(())
    }

    async fn forget(&self, key: &str) -> Result<(), CommandError> {
        let mut data = self
            .data
            .write()
            .map_err(|e| CommandError::Message(format!("Cache error: {}", e)))?;
        data.remove(key);
        Ok(())
    }

    async fn clear(&self, prefix: Option<&str>) -> Result<(), CommandError> {
        let mut data = self
            .data
            .write()
            .map_err(|e| CommandError::Message(format!("Cache error: {}", e)))?;
        if let Some(prefix) = prefix {
            data.retain(|k, _| !k.starts_with(prefix));
        } else {
            data.clear();
        }
        Ok(())
    }
}

// ============================================================================
// Queue
// ============================================================================

/// Default port for applications that have no queue dispatcher.
pub(crate) struct UnconfiguredQueue;

#[async_trait]
impl QueuePort for UnconfiguredQueue {
    async fn dispatch(&self, _: QueueJob) -> Result<(), CommandError> {
        Err(CommandError::Message(
            "No command queue is configured".into(),
        ))
    }
}

#[cfg(test)]
#[derive(Default)]
pub struct InMemoryQueue {
    jobs: RwLock<Vec<QueueJob>>,
}

#[cfg(test)]
#[async_trait]
impl QueuePort for InMemoryQueue {
    async fn dispatch(&self, job: QueueJob) -> Result<(), CommandError> {
        let mut jobs = self
            .jobs
            .write()
            .map_err(|e| CommandError::Message(format!("Queue error: {}", e)))?;
        jobs.push(job);
        Ok(())
    }
}

// ============================================================================
// Events
// ============================================================================

/// In-memory event bus
#[derive(Default)]
pub struct InMemoryEventBus {
    events: RwLock<Vec<DomainEvent>>,
}

#[async_trait]
impl EventPort for InMemoryEventBus {
    async fn publish(&self, event: DomainEvent) -> Result<(), CommandError> {
        let mut events = self
            .events
            .write()
            .map_err(|e| CommandError::Message(format!("Event error: {}", e)))?;
        events.push(event);
        Ok(())
    }
}

// ============================================================================
// Artifact Port (no-op stub for tests)
// ============================================================================

/// Local artifact port that writes files to the filesystem
#[derive(Default)]
#[allow(dead_code)]
pub struct LocalArtifactPort;

impl ArtifactPort for LocalArtifactPort {
    fn write_file(&self, _path: &str, _contents: &str, _force: bool) -> Result<(), CommandError> {
        Ok(())
    }
}

// ============================================================================
// Migration Service (no-op stub for tests)
// ============================================================================

/// SeaORM migration service stub
#[derive(Default)]
#[allow(dead_code)]
pub struct SeaOrmMigrationService;

#[async_trait]
impl MigrationPort for SeaOrmMigrationService {
    async fn apply(&self, _config: &Value, _dry_run: bool) -> Result<MigrationRun, CommandError> {
        Ok(MigrationRun::default())
    }

    async fn rollback(
        &self,
        _config: &Value,
        _dry_run: bool,
    ) -> Result<MigrationRun, CommandError> {
        Ok(MigrationRun::default())
    }
}

// ============================================================================
// Seed Service (no-op stub for tests)
// ============================================================================

/// SeaORM seed service stub
#[derive(Default)]
#[allow(dead_code)]
pub struct SeaOrmSeedService;

#[async_trait]
impl SeedPort for SeaOrmSeedService {
    async fn run(&self, _config: &Value, _dry_run: bool) -> Result<SeedRun, CommandError> {
        Ok(SeedRun::default())
    }
}

// ============================================================================
// In-Memory Storage (no-op stub for tests)
// ============================================================================

/// In-memory storage that implements StoragePort without filesystem access
#[derive(Default)]
#[allow(dead_code)]
pub struct InMemoryStorage {
    data: RwLock<HashMap<String, Vec<u8>>>,
}

#[async_trait]
impl StoragePort for InMemoryStorage {
    async fn put(
        &self,
        disk: &str,
        path: &str,
        contents: Vec<u8>,
    ) -> Result<StoredFile, CommandError> {
        let key = format!("{}/{}", disk, path);
        let size = contents.len() as u64;
        let mut data = self
            .data
            .write()
            .map_err(|e| CommandError::Message(format!("Storage error: {}", e)))?;
        data.insert(key, contents);
        Ok(StoredFile {
            disk: disk.to_string(),
            path: path.to_string(),
            size,
            url: None,
        })
    }

    async fn get(&self, disk: &str, path: &str) -> Result<Vec<u8>, CommandError> {
        let key = format!("{}/{}", disk, path);
        let data = self
            .data
            .read()
            .map_err(|e| CommandError::Message(format!("Storage error: {}", e)))?;
        data.get(&key)
            .cloned()
            .ok_or_else(|| CommandError::Message(format!("File not found: {}", key)))
    }

    async fn delete(&self, disk: &str, path: &str) -> Result<(), CommandError> {
        let key = format!("{}/{}", disk, path);
        let mut data = self
            .data
            .write()
            .map_err(|e| CommandError::Message(format!("Storage error: {}", e)))?;
        data.remove(&key);
        Ok(())
    }

    async fn exists(&self, disk: &str, path: &str) -> Result<bool, CommandError> {
        let key = format!("{}/{}", disk, path);
        let data = self
            .data
            .read()
            .map_err(|e| CommandError::Message(format!("Storage error: {}", e)))?;
        Ok(data.contains_key(&key))
    }

    async fn url(&self, disk: &str, path: &str) -> Result<String, CommandError> {
        Ok(format!("/storage/{}/{}", disk, path))
    }
}
