//! File cache with atomic replacement and per-directory process locks.

use crate::{Cache, CacheError, CacheResult};
use async_trait::async_trait;
use serde::{de::DeserializeOwned, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tempfile::NamedTempFile;

#[derive(Serialize, serde::Deserialize)]
struct FileCacheEntry {
    data: Vec<u8>,
    // Preserve files written by versions which stored only whole seconds.
    expires_at: u64,
    #[serde(default)]
    expires_nanos: u32,
}

fn timestamp() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

impl FileCacheEntry {
    fn new(data: Vec<u8>, ttl: Duration) -> CacheResult<Self> {
        let expires = timestamp()
            .checked_add(ttl)
            .ok_or_else(|| CacheError::Backend("File cache TTL out of range".into()))?;
        Ok(Self {
            data,
            expires_at: expires.as_secs(),
            expires_nanos: expires.subsec_nanos(),
        })
    }

    fn is_expired(&self) -> bool {
        let now = timestamp();
        (now.as_secs(), now.subsec_nanos()) >= (self.expires_at, self.expires_nanos)
    }
}

fn backend(error: impl std::fmt::Display) -> CacheError {
    CacheError::Backend(format!("File cache: {error}"))
}

/// A file cache shared by worker processes using the same directory.
pub struct FileDriver {
    path: PathBuf,
}

impl FileDriver {
    /// The caller must own the cache directory. Use a local filesystem that supports locks.
    ///
    /// ```no_run
    /// use rf_cache::drivers::file::FileDriver;
    /// let driver = FileDriver::new(std::env::temp_dir().join("app-cache")).unwrap();
    /// ```
    pub fn new(path: PathBuf) -> CacheResult<Self> {
        fs::create_dir_all(&path).map_err(backend)?;
        Ok(Self {
            path: path.canonicalize().map_err(backend)?,
        })
    }

    fn key_to_path(&self, key: &str) -> PathBuf {
        let filename = format!("{:x}.cache", md5::compute(key.as_bytes()));
        self.path.join(&filename[..2]).join(filename)
    }

    // Shard locks are separate from data files, which are replaced by rename.
    // A bounded number of lock files avoids keeping one mutex per historical key.
    fn lock_shard(shard: &Path) -> CacheResult<File> {
        fs::create_dir_all(shard).map_err(backend)?;
        if !shard.symlink_metadata().map_err(backend)?.is_dir() {
            return Err(backend("invalid cache directory"));
        }
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(shard.join(".rf-cache.lock"))
            .map_err(backend)?;
        lock.lock().map_err(backend)?;
        Ok(lock)
    }

    async fn with_entry<T, F>(&self, key: &str, op: F) -> CacheResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Path) -> CacheResult<T> + Send + 'static,
    {
        let path = self.key_to_path(key);
        tokio::task::spawn_blocking(move || {
            let _lock = Self::lock_shard(path.parent().ok_or_else(|| backend("invalid path"))?)?;
            op(&path)
        })
        .await
        .map_err(backend)?
    }

    fn read_entry(path: &Path) -> CacheResult<Option<FileCacheEntry>> {
        match path.symlink_metadata() {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(backend(error)),
            Ok(metadata) if !metadata.is_file() => return Err(backend("invalid cache entry")),
            _ => {}
        }
        let bytes = fs::read(path).map_err(backend)?;
        let entry: FileCacheEntry = serde_json::from_slice(&bytes)
            .map_err(|e| CacheError::Deserialization(e.to_string()))?;
        if entry.is_expired() {
            Self::remove(path)?;
            return Ok(None);
        }
        Ok(Some(entry))
    }

    fn write_entry(path: &Path, entry: &FileCacheEntry) -> CacheResult<()> {
        let dir = path.parent().ok_or_else(|| backend("invalid path"))?;
        let mut temp = NamedTempFile::new_in(dir).map_err(backend)?;
        let bytes =
            serde_json::to_vec(entry).map_err(|e| CacheError::Serialization(e.to_string()))?;
        temp.write_all(&bytes).map_err(backend)?;
        temp.as_file().sync_all().map_err(backend)?;
        temp.persist(path).map_err(backend)?;
        Ok(())
    }

    fn remove(path: &Path) -> CacheResult<()> {
        match fs::remove_file(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result.map_err(backend),
        }
    }

    // Walk only the two-character shards and filenames this driver creates.
    // Do not follow symlinks or recursively delete application directories.
    async fn sweep(&self, expired_only: bool) -> CacheResult<usize> {
        let root = self.path.clone();
        tokio::task::spawn_blocking(move || {
            let mut removed = 0;
            for item in fs::read_dir(root).map_err(backend)? {
                let shard = item.map_err(backend)?;
                let name = shard.file_name();
                let Some(prefix) = name.to_str() else {
                    continue;
                };
                if prefix.len() != 2
                    || !prefix.bytes().all(|b| b.is_ascii_hexdigit())
                    || !shard.file_type().map_err(backend)?.is_dir()
                {
                    continue;
                }
                let _lock = Self::lock_shard(&shard.path())?;
                for file in fs::read_dir(shard.path()).map_err(backend)? {
                    let file = file.map_err(backend)?;
                    if !file.file_type().map_err(backend)?.is_file() {
                        continue;
                    }
                    let name = file.file_name();
                    let Some(hash) = name.to_str().and_then(|n| n.strip_suffix(".cache")) else {
                        continue;
                    };
                    if hash.len() != 32
                        || !hash.starts_with(prefix)
                        || !hash
                            .bytes()
                            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                    {
                        continue;
                    }
                    let path = file.path();
                    if expired_only {
                        if Self::read_entry(&path)?.is_some() {
                            continue;
                        }
                    } else {
                        Self::remove(&path)?;
                    }
                    removed += 1;
                }
            }
            Ok(removed)
        })
        .await
        .map_err(backend)?
    }

    /// Remove expired entries in all shards and return the number removed.
    pub async fn cleanup_expired(&self) -> CacheResult<usize> {
        self.sweep(true).await
    }
}

#[async_trait]
impl Cache for FileDriver {
    async fn get<T: DeserializeOwned + Send>(&self, key: &str) -> CacheResult<Option<T>> {
        self.with_entry(key, Self::read_entry)
            .await?
            .map(|entry| {
                serde_json::from_slice(&entry.data)
                    .map_err(|e| CacheError::Deserialization(e.to_string()))
            })
            .transpose()
    }

    async fn set<T: Serialize + Sync>(
        &self,
        key: &str,
        value: &T,
        ttl: Duration,
    ) -> CacheResult<()> {
        let data =
            serde_json::to_vec(value).map_err(|e| CacheError::Serialization(e.to_string()))?;
        self.with_entry(key, move |path| {
            Self::write_entry(path, &FileCacheEntry::new(data, ttl)?)
        })
        .await
    }

    async fn delete(&self, key: &str) -> CacheResult<()> {
        self.with_entry(key, Self::remove).await
    }

    async fn exists(&self, key: &str) -> CacheResult<bool> {
        Ok(self.with_entry(key, Self::read_entry).await?.is_some())
    }

    async fn touch(&self, key: &str, ttl: Duration) -> CacheResult<bool> {
        self.with_entry(key, move |path| {
            let Some(entry) = Self::read_entry(path)? else {
                return Ok(false);
            };
            Self::write_entry(path, &FileCacheEntry::new(entry.data, ttl)?)?;
            Ok(true)
        })
        .await
    }

    async fn flush(&self) -> CacheResult<()> {
        self.sweep(false).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn test_file_driver_basic_operations() {
        let temp_dir = tempdir().unwrap();
        let driver = FileDriver::new(temp_dir.path().to_path_buf()).unwrap();

        // Test set and get
        driver
            .set("test_key", &"test_value", Duration::from_secs(60))
            .await
            .unwrap();

        let value: Option<String> = driver.get("test_key").await.unwrap();
        assert_eq!(value, Some("test_value".to_string()));

        // Test exists
        assert!(driver.exists("test_key").await.unwrap());

        // Test delete
        driver.delete("test_key").await.unwrap();
        let value: Option<String> = driver.get("test_key").await.unwrap();
        assert_eq!(value, None);
        assert!(!driver.exists("test_key").await.unwrap());
    }

    #[tokio::test]
    async fn test_file_driver_expiration() {
        let temp_dir = tempdir().unwrap();
        let driver = FileDriver::new(temp_dir.path().to_path_buf()).unwrap();

        // Set with short TTL
        driver
            .set("expire_key", &"value", Duration::from_millis(100))
            .await
            .unwrap();

        let value: Option<String> = driver.get("expire_key").await.unwrap();
        assert_eq!(value, Some("value".to_string()));

        // Wait for expiration
        tokio::time::sleep(Duration::from_millis(150)).await;

        let value: Option<String> = driver.get("expire_key").await.unwrap();
        assert_eq!(value, None);
    }

    #[tokio::test]
    async fn test_file_driver_flush() {
        let temp_dir = tempdir().unwrap();
        let driver = FileDriver::new(temp_dir.path().to_path_buf()).unwrap();

        // Set multiple keys
        driver
            .set("key1", &"value1", Duration::from_secs(60))
            .await
            .unwrap();
        driver
            .set("key2", &"value2", Duration::from_secs(60))
            .await
            .unwrap();

        // Flush all
        driver.flush().await.unwrap();

        // Verify all deleted
        assert!(!driver.exists("key1").await.unwrap());
        assert!(!driver.exists("key2").await.unwrap());
    }

    #[tokio::test]
    async fn test_file_driver_cleanup_expired() {
        let temp_dir = tempdir().unwrap();
        let driver = FileDriver::new(temp_dir.path().to_path_buf()).unwrap();

        // Set keys with different TTLs
        driver
            .set("long_key", &"value", Duration::from_secs(60))
            .await
            .unwrap();
        driver
            .set("short_key", &"value", Duration::from_millis(50))
            .await
            .unwrap();

        // Wait for short key to expire
        tokio::time::sleep(Duration::from_millis(100)).await;

        // Clean up expired
        let removed = driver.cleanup_expired().await.unwrap();
        assert_eq!(removed, 1);

        // Verify long key still exists
        assert!(driver.exists("long_key").await.unwrap());
        assert!(!driver.exists("short_key").await.unwrap());
    }

    #[tokio::test]
    async fn file_cache_preserves_unrelated_files_and_legacy_entries() {
        let root = tempdir().unwrap();
        let driver = FileDriver::new(root.path().to_owned()).unwrap();
        driver
            .set("item", &42, Duration::from_secs(60))
            .await
            .unwrap();
        let path = driver.key_to_path("item");
        let neighbor = path.with_file_name("unrelated.cache");
        let sibling = root.path().join("README");
        fs::write(&neighbor, "neighbor").unwrap();
        fs::write(&sibling, "sibling").unwrap();
        // Files from earlier versions store only seconds and must still load.
        fs::write(
            &path,
            serde_json::to_vec(&serde_json::json!({
                "data": [52,50], "expires_at": timestamp().as_secs() + 60
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(driver.get::<i32>("item").await.unwrap(), Some(42));
        assert!(driver
            .touch("item", Duration::from_millis(150))
            .await
            .unwrap());
        assert_eq!(driver.get::<i32>("item").await.unwrap(), Some(42));
        assert!(driver.touch("item", Duration::ZERO).await.unwrap());
        assert!(!driver.touch("item", Duration::from_secs(1)).await.unwrap());
        driver
            .set("item", &42, Duration::from_secs(60))
            .await
            .unwrap();
        driver.flush().await.unwrap();
        assert!(!path.exists());
        assert_eq!(fs::read_to_string(neighbor).unwrap(), "neighbor");
        assert_eq!(fs::read_to_string(sibling).unwrap(), "sibling");
    }

    #[tokio::test]
    async fn independent_file_drivers_replace_the_same_key_atomically() {
        let root = tempdir().unwrap();
        let mut writers = vec![];
        for index in 0_u8..12 {
            let driver = FileDriver::new(root.path().to_owned()).unwrap();
            writers.push(tokio::spawn(async move {
                driver
                    .set("shared", &vec![index; 4096], Duration::from_secs(60))
                    .await
                    .unwrap();
                let read: Vec<u8> = driver.get("shared").await.unwrap().unwrap();
                assert_eq!(read.len(), 4096);
                assert!(read.iter().all(|byte| *byte == read[0]));
            }));
        }
        for writer in writers {
            writer.await.unwrap();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn file_driver_does_not_follow_symlinked_shards() {
        let root = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let driver = FileDriver::new(root.path().to_owned()).unwrap();
        let outside_driver = FileDriver::new(outside.path().to_owned()).unwrap();
        outside_driver
            .set("key", &12, Duration::from_secs(60))
            .await
            .unwrap();
        std::os::unix::fs::symlink(
            outside_driver.key_to_path("key").parent().unwrap(),
            driver.key_to_path("key").parent().unwrap(),
        )
        .unwrap();
        assert!(driver.get::<u8>("key").await.is_err());
        assert!(driver
            .set("key", &6, Duration::from_secs(60))
            .await
            .is_err());
        driver.flush().await.unwrap();
        assert_eq!(outside_driver.get::<u8>("key").await.unwrap(), Some(12));
    }
}
