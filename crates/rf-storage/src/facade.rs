//! Storage facade providing Laravel-style static storage API

#[cfg(feature = "s3")]
use crate::storage_manager::ObjectDisk;
use crate::storage_manager::{StorageDisk, GLOBAL_STORAGE};
use std::path::Path;

/// The StorageFacade providing a static-like API for file storage.
///
/// Static operations use the default local disk. Named disks also expose
/// async operations for local and, with the `s3` feature, S3 storage.
///
/// # Examples
///
/// ```rust,no_run
/// use rf_storage::StorageFacade;
///
/// # fn example() -> Result<(), Box<dyn std::error::Error>> {
/// // Put a file
/// StorageFacade::put("file.txt", b"Hello, World!".to_vec())?;
///
/// // Get a file
/// let contents = StorageFacade::get("file.txt")?;
///
/// // Check if exists
/// if StorageFacade::exists("file.txt") {
///     println!("File exists!");
/// }
///
/// // Delete file
/// StorageFacade::delete("file.txt")?;
/// # Ok(())
/// # }
/// ```
pub struct StorageFacade;

#[rf_macros::script_facade(crate::storage_manager::ScriptStorageDisk)]
impl StorageFacade {
    /// Put a file
    pub fn put(path: &str, contents: Vec<u8>) -> Result<(), String> {
        let mut manager = GLOBAL_STORAGE.write().unwrap();
        manager.put(path, contents)
    }

    /// Get a file's contents
    pub fn get(path: &str) -> Result<Vec<u8>, String> {
        let manager = GLOBAL_STORAGE.read().unwrap();
        manager.get(path)
    }

    /// Get a file's contents as a string
    pub fn get_string(path: &str) -> Result<String, String> {
        let contents = Self::get(path)?;
        String::from_utf8(contents).map_err(|e| format!("Failed to convert file to UTF-8: {}", e))
    }

    /// Check if a file exists
    pub fn exists(path: &str) -> bool {
        let manager = GLOBAL_STORAGE.read().unwrap();
        manager.exists(path)
    }

    /// Build a relative URL for a public file served under `/storage/`.
    /// This does not expose the file, check existence or authorize a request.
    /// Private downloads should use the application's authenticated route.
    pub fn url(path: &str) -> Result<String, String> {
        let key = crate::storage_manager::object_key(path)?;
        Ok(crate::storage_manager::encoded_url("/storage", key))
    }

    /// Delete a file
    pub fn delete(path: &str) -> Result<(), String> {
        let mut manager = GLOBAL_STORAGE.write().unwrap();
        manager.delete(path)
    }

    /// Get the size of a file
    pub fn size(path: &str) -> Result<u64, String> {
        let manager = GLOBAL_STORAGE.read().unwrap();
        manager.size(path)
    }

    /// List all files
    pub fn files() -> Vec<String> {
        let manager = GLOBAL_STORAGE.read().unwrap();
        manager.files()
    }

    /// List all files in a directory
    pub fn files_in(directory: &str) -> Vec<String> {
        let manager = GLOBAL_STORAGE.read().unwrap();
        manager.files_in(directory)
    }

    /// Get all directories
    pub fn directories() -> Vec<String> {
        let manager = GLOBAL_STORAGE.read().unwrap();
        manager.directories()
    }

    /// Copy a file
    pub fn copy(from: &str, to: &str) -> Result<(), String> {
        let mut manager = GLOBAL_STORAGE.write().unwrap();
        manager.copy(from, to)
    }

    /// Move a file
    pub fn move_file(from: &str, to: &str) -> Result<(), String> {
        let mut manager = GLOBAL_STORAGE.write().unwrap();
        manager.move_file(from, to)
    }

    /// Prepend content to a file
    pub fn prepend(path: &str, data: Vec<u8>) -> Result<(), String> {
        let mut manager = GLOBAL_STORAGE.write().unwrap();
        manager.prepend(path, data)
    }

    /// Append content to a file
    pub fn append(path: &str, data: Vec<u8>) -> Result<(), String> {
        let mut manager = GLOBAL_STORAGE.write().unwrap();
        manager.append(path, data)
    }

    /// Get the current disk name
    pub fn disk_name() -> String {
        let manager = GLOBAL_STORAGE.read().unwrap();
        manager.disk_name().to_string()
    }

    /// Get a handle to a configured local or S3 disk without changing the default.
    ///
    /// An unknown name returns an error from the handle's operations.
    pub fn disk(name: &str) -> StorageDisk {
        GLOBAL_STORAGE.read().unwrap().disk(name)
    }

    /// Register a named S3-compatible disk without contacting the bucket.
    /// Available with the `s3` feature.
    /// Call `disk(name).check_async().await` to verify HeadBucket access.
    /// The default disk remains local. Existing handles keep their configuration.
    #[cfg(feature = "s3")]
    pub async fn configure_s3_disk(name: &str, config: crate::S3Config) -> Result<(), String> {
        let disk = ObjectDisk::new(config).await?;
        GLOBAL_STORAGE
            .write()
            .map_err(|_| "Storage registry lock poisoned")?
            .register_s3(name, disk)
    }

    /// Register a local disk rooted in a directory managed by this app.
    ///
    /// Creates the directory if needed. Configure disks at startup with the
    /// same roots to reuse their files after a restart.
    pub fn configure_local_disk(name: &str, root: impl AsRef<Path>) -> Result<(), String> {
        GLOBAL_STORAGE
            .write()
            .unwrap()
            .configure_local_disk(name, root)
    }

    /// Get the base directory files are persisted under.
    pub fn root() -> std::path::PathBuf {
        let manager = GLOBAL_STORAGE.read().unwrap();
        manager.root().to_path_buf()
    }

    /// Set the base directory files are persisted under.
    pub fn set_root(root: impl Into<std::path::PathBuf>) {
        let mut manager = GLOBAL_STORAGE.write().unwrap();
        manager.set_root(root);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Once;

    // The facade is backed by a process-global manager. Point it at a single,
    // deterministic temp directory so tests persist to a scratch location
    // (never the repo) without racing on distinct file names.
    static INIT: Once = Once::new();

    fn setup() {
        INIT.call_once(|| {
            let dir = std::env::temp_dir().join("rf_storage_facade_tests");
            let _ = std::fs::remove_dir_all(&dir);
            StorageFacade::set_root(&dir);
        });
    }

    #[test]
    fn test_storage_put_get() {
        setup();
        let contents = b"Hello, World!".to_vec();
        StorageFacade::put("test_facade_put.txt", contents.clone()).unwrap();

        let retrieved = StorageFacade::get("test_facade_put.txt").unwrap();
        assert_eq!(retrieved, contents);

        // Proves it went to a real file on disk.
        assert!(StorageFacade::root().join("test_facade_put.txt").is_file());
    }

    #[test]
    fn test_storage_exists() {
        setup();
        let path = "test_facade_exists.txt";
        StorageFacade::put(path, b"test".to_vec()).unwrap();

        assert!(StorageFacade::exists(path));
        assert!(!StorageFacade::exists("nonexistent_facade.txt"));
    }

    #[test]
    fn test_storage_delete() {
        setup();
        let path = "test_facade_delete.txt";
        StorageFacade::put(path, b"test".to_vec()).unwrap();
        assert!(StorageFacade::exists(path));

        StorageFacade::delete(path).unwrap();
        assert!(!StorageFacade::exists(path));
    }

    #[test]
    fn named_facade_handles_are_independent_of_the_default_and_each_other() {
        setup();
        let dir = tempfile::tempdir().unwrap();
        let uploads = dir.path().join("uploads");
        let archives = dir.path().join("archives");
        StorageFacade::configure_local_disk("test-uploads", &uploads).unwrap();
        StorageFacade::configure_local_disk("test-archives", &archives).unwrap();

        let path = "facade_named_shared.txt";
        StorageFacade::put(path, b"default".to_vec()).unwrap();
        let upload_disk = StorageFacade::disk("test-uploads");
        let archive_disk = StorageFacade::disk("test-archives");
        std::thread::scope(|scope| {
            scope.spawn(|| upload_disk.put(path, b"upload".to_vec()).unwrap());
            scope.spawn(|| archive_disk.put(path, b"archive".to_vec()).unwrap());
        });

        assert_eq!(upload_disk.get(path).unwrap(), b"upload");
        assert_eq!(archive_disk.get(path).unwrap(), b"archive");
        assert_eq!(std::fs::read(uploads.join(path)).unwrap(), b"upload");
        assert_eq!(std::fs::read(archives.join(path)).unwrap(), b"archive");
        assert_eq!(StorageFacade::get(path).unwrap(), b"default");
        assert_eq!(StorageFacade::disk_name(), "local");

        let missing = StorageFacade::disk("test-unconfigured");
        for error in [
            missing.put(path, b"wrong disk".to_vec()).unwrap_err(),
            missing.get(path).unwrap_err(),
            missing.exists(path).unwrap_err(),
            missing.files().unwrap_err(),
        ] {
            assert!(error.contains("test-unconfigured") && error.contains("not configured"));
        }
        assert_eq!(StorageFacade::get(path).unwrap(), b"default");
    }
}
