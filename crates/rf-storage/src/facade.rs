//! Storage facade providing Laravel-style static storage API

#[cfg(feature = "s3")]
use crate::storage_manager::ObjectDisk;
use crate::storage_manager::StorageDisk;
use crate::{fake::ACTIVE_FAKE, StorageFake, StorageManagerFacade, GLOBAL_STORAGE};
use std::{fmt::Write, io, path::PathBuf, sync::RwLock};

const PUBLIC_MOUNT: &str = "/storage";

fn with_manager<T>(run: impl FnOnce(&RwLock<StorageManagerFacade>) -> T) -> T {
    if let Ok(fake) = ACTIVE_FAKE.try_with(Clone::clone) {
        run(fake.manager())
    } else {
        run(&GLOBAL_STORAGE)
    }
}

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

impl StorageFacade {
    /// Create a private on-disk fake. Activate it with [`StorageFake::scope`]
    /// or [`StorageFake::scope_sync`].
    pub fn fake() -> io::Result<StorageFake> {
        StorageFake::new()
    }

    /// Put a file
    pub fn put(path: &str, contents: Vec<u8>) -> Result<(), String> {
        with_manager(|manager| manager.write().unwrap().put(path, contents))
    }

    /// Get a file's contents
    pub fn get(path: &str) -> Result<Vec<u8>, String> {
        with_manager(|manager| manager.read().unwrap().get(path))
    }

    /// Get a file's contents as a string
    pub fn get_string(path: &str) -> Result<String, String> {
        let contents = Self::get(path)?;
        String::from_utf8(contents).map_err(|e| format!("Failed to convert file to UTF-8: {}", e))
    }

    /// Check if a file exists
    pub fn exists(path: &str) -> bool {
        with_manager(|manager| manager.read().unwrap().exists(path))
    }

    /// Delete a file
    pub fn delete(path: &str) -> Result<(), String> {
        with_manager(|manager| manager.write().unwrap().delete(path))
    }

    /// Get the size of a file
    pub fn size(path: &str) -> Result<u64, String> {
        with_manager(|manager| manager.read().unwrap().size(path))
    }

    /// List all files
    pub fn files() -> Vec<String> {
        with_manager(|manager| manager.read().unwrap().files())
    }

    /// List all files in a directory
    pub fn files_in(directory: &str) -> Vec<String> {
        with_manager(|manager| manager.read().unwrap().files_in(directory))
    }

    /// Get all directories
    pub fn directories() -> Vec<String> {
        with_manager(|manager| manager.read().unwrap().directories())
    }

    /// Copy a file
    pub fn copy(from: &str, to: &str) -> Result<(), String> {
        with_manager(|manager| manager.write().unwrap().copy(from, to))
    }

    /// Move a file
    pub fn move_file(from: &str, to: &str) -> Result<(), String> {
        with_manager(|manager| manager.write().unwrap().move_file(from, to))
    }

    /// Prepend content to a file
    pub fn prepend(path: &str, data: Vec<u8>) -> Result<(), String> {
        with_manager(|manager| manager.write().unwrap().prepend(path, data))
    }

    /// Append content to a file
    pub fn append(path: &str, data: Vec<u8>) -> Result<(), String> {
        with_manager(|manager| manager.write().unwrap().append(path, data))
    }

    /// Get the current disk name
    pub fn disk_name() -> String {
        with_manager(|manager| manager.read().unwrap().disk_name().to_string())
    }

    /// Return a handle to a named disk without changing the global default.
    /// Fake scopes keep every alias on their private test disk.
    pub fn disk(name: &str) -> StorageDisk {
        if let Ok(fake) = ACTIVE_FAKE.try_with(Clone::clone) {
            return fake
                .manager()
                .write()
                .unwrap()
                .alias_default_disk_for_fake(name);
        }
        GLOBAL_STORAGE.read().unwrap().disk(name)
    }

    /// Select a configured local disk for the static facade methods.
    pub fn use_disk(name: &str) -> Result<(), String> {
        with_manager(|manager| manager.write().unwrap().set_disk(name.to_owned()))
    }

    pub fn configure_local_disk(
        name: &str,
        root: impl AsRef<std::path::Path>,
    ) -> Result<(), String> {
        if ACTIVE_FAKE.try_with(|_| ()).is_ok() {
            return Err("Cannot register a storage disk inside a fake scope".into());
        }
        GLOBAL_STORAGE
            .write()
            .unwrap()
            .configure_local_disk(name, root)
    }

    #[cfg(feature = "s3")]
    pub async fn configure_s3_disk(name: &str, config: crate::S3Config) -> Result<(), String> {
        if ACTIVE_FAKE.try_with(|_| ()).is_ok() {
            return Err("Cannot register a storage disk inside a fake scope".into());
        }
        let disk = ObjectDisk::new(config).await?;
        GLOBAL_STORAGE
            .write()
            .map_err(|_| "Storage registry lock poisoned")?
            .register_s3(name, disk)
    }

    /// Get the base directory files are persisted under.
    pub fn root() -> PathBuf {
        with_manager(|manager| manager.read().unwrap().root().to_path_buf())
    }

    /// Set the base directory files are persisted under.
    ///
    /// # Panics
    /// Panics within a fake scope, where the temporary root is fixed. Use
    /// [`Self::try_set_root`] to handle rejection without panicking.
    pub fn set_root(root: impl Into<PathBuf>) {
        Self::try_set_root(root).expect("Could not set storage root");
    }

    /// Set the global storage root, or reject the change in a fake scope.
    pub fn try_set_root(root: impl Into<PathBuf>) -> Result<(), String> {
        if ACTIVE_FAKE.try_with(|_| ()).is_ok() {
            return Err("Cannot set the storage root inside a fake scope".into());
        }
        GLOBAL_STORAGE.write().unwrap().set_root(root);
        Ok(())
    }

    /// Build a root-relative URL under `/storage` from a logical file key.
    /// Mount your own public route there to serve files. The fake instead
    /// uses its unique test-only mount. This method does not check whether
    /// the file exists or expose its location on disk.
    pub fn url(key: &str) -> Result<String, String> {
        let key = key.strip_prefix('/').unwrap_or(key);
        let key = crate::storage_manager::object_key(key)?;
        let mut url = ACTIVE_FAKE
            .try_with(|fake| fake.public_mount().to_owned())
            .unwrap_or_else(|_| PUBLIC_MOUNT.to_owned());
        url.push('/');
        for byte in key.bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/') {
                url.push(char::from(byte));
            } else {
                write!(url, "%{byte:02X}").expect("writing to String cannot fail");
            }
        }
        Ok(url)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_storage_put_get() {
        let fake = StorageFacade::fake().unwrap();
        let contents = b"Hello, World!".to_vec();
        fake.scope_sync(|| {
            StorageFacade::put("file.txt", contents.clone()).unwrap();
            assert_eq!(StorageFacade::get("file.txt").unwrap(), contents);
        });
        assert!(fake.root().join("file.txt").is_file());
    }

    #[test]
    fn test_storage_exists() {
        StorageFacade::fake().unwrap().scope_sync(|| {
            StorageFacade::put("file.txt", b"test".to_vec()).unwrap();
            assert!(StorageFacade::exists("file.txt"));
            assert!(!StorageFacade::exists("missing.txt"));
        });
    }

    #[test]
    fn test_storage_delete() {
        let fake = StorageFacade::fake().unwrap();
        fake.scope_sync(|| {
            StorageFacade::put("file.txt", b"test".to_vec()).unwrap();
            StorageFacade::delete("file.txt").unwrap();
        });
        fake.assert_missing("file.txt");
    }

    #[test]
    fn named_facade_handles_are_independent_of_the_default_and_each_other() {
        let dir = tempfile::tempdir().unwrap();
        let uploads = dir.path().join("uploads");
        let archives = dir.path().join("archives");
        StorageFacade::configure_local_disk("test-uploads", &uploads).unwrap();
        StorageFacade::configure_local_disk("test-archives", &archives).unwrap();

        // Keep the real default disk active while isolating the fixture per run.
        let root = StorageFacade::root();
        std::fs::create_dir_all(&root).unwrap();
        let fixture = tempfile::tempdir_in(&root).unwrap();
        let relative = format!(
            "{}/shared.txt",
            fixture.path().file_name().unwrap().to_str().unwrap()
        );
        let path = relative.as_str();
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
