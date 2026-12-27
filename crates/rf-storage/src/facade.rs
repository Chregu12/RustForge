//! Storage facade providing Laravel-style static storage API

use crate::{fake::ACTIVE_FAKE, local_path, StorageFake, StorageManagerFacade, GLOBAL_STORAGE};
use std::{
    fmt::Write,
    io,
    path::{Component, PathBuf},
    sync::RwLock,
};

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
/// Simple, Laravel-style API - no `.await` needed anywhere!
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

    /// Set the current disk label. A fake keeps using its private directory.
    pub fn disk(name: &str) {
        with_manager(|manager| manager.write().unwrap().set_disk(name.to_string()))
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
        if key.contains('\\') {
            return Err("Expected a forward-slash storage key".into());
        }
        let path = local_path::relative_key(key).map_err(|error| error.to_string())?;
        let mut url = ACTIVE_FAKE
            .try_with(|fake| fake.public_mount().to_owned())
            .unwrap_or_else(|_| PUBLIC_MOUNT.to_owned());
        let prefix_len = url.len();
        for component in path.components() {
            if let Component::Normal(segment) = component {
                url.push('/');
                for byte in segment.as_encoded_bytes() {
                    if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
                        url.push(char::from(*byte));
                    } else {
                        write!(url, "%{byte:02X}").expect("writing to String cannot fail");
                    }
                }
            }
        }
        if url.len() == prefix_len {
            return Err("Expected a file key for the storage URL".into());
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
}
