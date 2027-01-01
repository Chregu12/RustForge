//! Named local and S3-compatible disks backing the storage facade.

#[cfg(feature = "s3")]
use crate::{BridgedStorage, S3Config, S3Storage, Storage};

use once_cell::sync::Lazy;
use std::collections::HashMap;
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};
#[cfg(feature = "s3")]
use std::sync::OnceLock;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

/// Default base directory for the local disk when no override is provided.
pub const DEFAULT_STORAGE_ROOT: &str = "./storage/app";

/// Environment variable used to override the base storage directory.
pub const STORAGE_ROOT_ENV: &str = "RF_STORAGE_ROOT";

/// Process-wide storage configuration.
pub static GLOBAL_STORAGE: Lazy<RwLock<StorageManagerFacade>> =
    Lazy::new(|| RwLock::new(StorageManagerFacade::new()));

/// A handle to a named local or S3 disk. Reconfiguration affects new handles
/// only. Unknown names always return an error instead of using another disk.
#[derive(Clone)]
pub struct StorageDisk {
    disk: Result<Backend, String>,
}

#[derive(Clone)]
enum Backend {
    Local(Arc<LocalDisk>),
    #[cfg(feature = "s3")]
    S3(Arc<ObjectDisk>),
}

#[cfg(feature = "s3")]
pub(crate) struct ObjectDisk {
    client: S3Storage,
    config: S3Config,
    blocking: OnceLock<Result<BridgedStorage, String>>,
}

#[cfg(feature = "s3")]
impl ObjectDisk {
    pub(crate) async fn new(config: S3Config) -> Result<Self, String> {
        let client = S3Storage::new(config.clone())
            .await
            .map_err(|e| e.to_string())?;
        Ok(Self {
            client,
            config,
            blocking: OnceLock::new(),
        })
    }

    // Never let synchronous calls wait for a pooled connection whose reactor
    // is on the blocked caller's runtime. Create a separate pool on first use.
    fn blocking(&self) -> Result<&BridgedStorage, String> {
        self.blocking
            .get_or_init(|| {
                BridgedStorage::connect_s3(self.config.clone()).map_err(|e| e.to_string())
            })
            .as_ref()
            .map_err(Clone::clone)
    }
}

pub(crate) fn encoded_url(base: &str, path: &str) -> String {
    let mut url = format!("{}/", base);
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'/') {
            url.push(char::from(byte));
        } else {
            url.push('%');
            url.push(char::from(HEX[usize::from(byte >> 4)]));
            url.push(char::from(HEX[usize::from(byte & 15)]));
        }
    }
    url
}

pub(crate) fn object_key(path: &str) -> Result<&str, String> {
    if path.len() > 1024
        || path.contains('\\')
        || path.chars().any(char::is_control)
        || path.split('/').any(|part| matches!(part, "" | "." | ".."))
    {
        return Err("Invalid object key".into());
    }
    Ok(path)
}

#[cfg(feature = "s3")]
fn object_prefix(directory: &str) -> Result<String, String> {
    if directory.is_empty() {
        return Ok(String::new());
    }
    let directory = directory.strip_suffix('/').unwrap_or(directory);
    Ok(format!("{}/", object_key(directory)?))
}

#[cfg(feature = "s3")]
fn file_keys(keys: Vec<String>) -> Vec<String> {
    keys.into_iter()
        .filter(|key| object_key(key).is_ok())
        .collect()
}

#[rf_macros::script_facade]
impl StorageDisk {
    fn backend(&self) -> Result<&Backend, String> {
        self.disk.as_ref().map_err(Clone::clone)
    }

    fn local<T>(
        &self,
        operation: impl FnOnce(&LocalDisk) -> Result<T, String>,
    ) -> Result<T, String> {
        #[cfg(not(feature = "s3"))]
        let Backend::Local(disk) = self.backend()?;
        #[cfg(feature = "s3")]
        let Backend::Local(disk) = self.backend()? else {
            return Err("This operation requires a local storage disk".into());
        };
        let _guard = disk
            .operations
            .lock()
            .map_err(|_| "Storage disk lock poisoned")?;
        operation(disk)
    }

    async fn local_async<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&LocalDisk) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        let handle = self.clone();
        tokio::task::spawn_blocking(move || handle.local(operation))
            .await
            .map_err(|_| "Storage worker stopped".to_owned())?
    }

    /// Check the configured directory or send a HeadBucket request.
    pub async fn check_async(&self) -> Result<(), String> {
        match self.backend()? {
            Backend::Local(_) => {
                self.local_async(|d| {
                    fs::read_dir(d.resolve("", true)?)
                        .map(|_| ())
                        .map_err(|e| e.to_string())
                })
                .await
            }
            #[cfg(feature = "s3")]
            Backend::S3(d) => d.client.check_bucket().await.map_err(|e| e.to_string()),
        }
    }

    /// Write a file, replacing an existing object at the same key.
    pub fn put(&self, path: &str, contents: Vec<u8>) -> Result<(), String> {
        match self.backend()? {
            Backend::Local(_) => self.local(|d| d.put(path, &contents)),
            #[cfg(feature = "s3")]
            Backend::S3(d) => d
                .blocking()?
                .put(object_key(path)?, contents)
                .map_err(|e| e.to_string()),
        }
    }

    /// Write without blocking the calling executor.
    pub async fn put_async(&self, path: &str, contents: Vec<u8>) -> Result<(), String> {
        match self.backend()? {
            Backend::Local(_) => {
                let path = path.to_owned();
                self.local_async(move |d| d.put(&path, &contents)).await
            }
            #[cfg(feature = "s3")]
            Backend::S3(d) => d
                .client
                .put(object_key(path)?, contents)
                .await
                .map_err(|e| e.to_string()),
        }
    }

    /// Read the entire file into memory.
    pub fn get(&self, path: &str) -> Result<Vec<u8>, String> {
        match self.backend()? {
            Backend::Local(_) => self.local(|d| d.get(path)),
            #[cfg(feature = "s3")]
            Backend::S3(d) => d
                .blocking()?
                .get(object_key(path)?)
                .map_err(|e| e.to_string()),
        }
    }

    /// Read the entire file without blocking the calling executor.
    pub async fn get_async(&self, path: &str) -> Result<Vec<u8>, String> {
        self.get_bounded_async(path, usize::MAX).await
    }

    /// Read at most limit bytes. An oversized file produces an error, never a partial result.
    pub async fn get_bounded_async(&self, path: &str, limit: usize) -> Result<Vec<u8>, String> {
        match self.backend()? {
            Backend::Local(_) => {
                let path = path.to_owned();
                self.local_async(move |d| d.get_bounded(&path, limit)).await
            }
            #[cfg(feature = "s3")]
            Backend::S3(d) => d
                .client
                .get_bounded(object_key(path)?, limit)
                .await
                .map_err(|e| e.to_string()),
        }
    }

    /// Read a UTF-8 text file.
    pub fn get_string(&self, path: &str) -> Result<String, String> {
        String::from_utf8(self.get(path)?)
            .map_err(|error| format!("Failed to convert file to UTF-8: {error}"))
    }

    /// Check for a file. Service failures propagate to the caller.
    pub fn exists(&self, path: &str) -> Result<bool, String> {
        match self.backend()? {
            Backend::Local(_) => self.local(|d| d.exists(path)),
            #[cfg(feature = "s3")]
            Backend::S3(d) => d
                .blocking()?
                .exists(object_key(path)?)
                .map_err(|e| e.to_string()),
        }
    }

    /// Check for a file without blocking the calling executor.
    pub async fn exists_async(&self, path: &str) -> Result<bool, String> {
        match self.backend()? {
            Backend::Local(_) => {
                let path = path.to_owned();
                self.local_async(move |d| d.exists(&path)).await
            }
            #[cfg(feature = "s3")]
            Backend::S3(d) => d
                .client
                .exists(object_key(path)?)
                .await
                .map_err(|e| e.to_string()),
        }
    }

    /// Delete a file.
    pub fn delete(&self, path: &str) -> Result<(), String> {
        match self.backend()? {
            Backend::Local(_) => self.local(|d| d.delete(path)),
            #[cfg(feature = "s3")]
            Backend::S3(d) => d
                .blocking()?
                .delete(object_key(path)?)
                .map_err(|e| e.to_string()),
        }
    }

    /// Delete without blocking the calling executor.
    pub async fn delete_async(&self, path: &str) -> Result<(), String> {
        match self.backend()? {
            Backend::Local(_) => {
                let path = path.to_owned();
                self.local_async(move |d| d.delete(&path)).await
            }
            #[cfg(feature = "s3")]
            Backend::S3(d) => d
                .client
                .delete(object_key(path)?)
                .await
                .map_err(|e| e.to_string()),
        }
    }

    /// Return the file size in bytes.
    pub fn size(&self, path: &str) -> Result<u64, String> {
        match self.backend()? {
            Backend::Local(_) => self.local(|d| d.size(path)),
            #[cfg(feature = "s3")]
            Backend::S3(d) => d
                .blocking()?
                .size(object_key(path)?)
                .map_err(|e| e.to_string()),
        }
    }

    /// Return the size in bytes without blocking the calling executor.
    pub async fn size_async(&self, path: &str) -> Result<u64, String> {
        match self.backend()? {
            Backend::Local(_) => {
                let path = path.to_owned();
                self.local_async(move |d| d.size(&path)).await
            }
            #[cfg(feature = "s3")]
            Backend::S3(d) => d
                .client
                .size(object_key(path)?)
                .await
                .map_err(|e| e.to_string()),
        }
    }

    /// List files recursively.
    pub fn files(&self) -> Result<Vec<String>, String> {
        self.files_in("")
    }

    /// List files recursively without blocking the calling executor.
    pub async fn files_async(&self) -> Result<Vec<String>, String> {
        self.files_in_async("").await
    }

    /// List files under a directory, excluding similarly named siblings.
    pub fn files_in(&self, directory: &str) -> Result<Vec<String>, String> {
        match self.backend()? {
            Backend::Local(_) => self.local(|d| d.list(directory, false)),
            #[cfg(feature = "s3")]
            Backend::S3(d) => d
                .blocking()?
                .list(&object_prefix(directory)?)
                .map(file_keys)
                .map_err(|e| e.to_string()),
        }
    }

    /// List a directory recursively without blocking the calling executor.
    pub async fn files_in_async(&self, directory: &str) -> Result<Vec<String>, String> {
        match self.backend()? {
            Backend::Local(_) => {
                let directory = directory.to_owned();
                self.local_async(move |d| d.list(&directory, false)).await
            }
            #[cfg(feature = "s3")]
            Backend::S3(d) => d
                .client
                .list(&object_prefix(directory)?)
                .await
                .map(file_keys)
                .map_err(|e| e.to_string()),
        }
    }

    /// Return a signed GET URL on S3. Local disks return None.
    pub fn temporary_url(
        &self,
        path: &str,
        expires_in: Duration,
    ) -> Result<Option<String>, String> {
        #[cfg(not(feature = "s3"))]
        let _ = expires_in;
        match self.backend()? {
            Backend::Local(_) => self.local(|d| d.resolve(path, false).map(|_| None)),
            #[cfg(feature = "s3")]
            Backend::S3(d) => {
                let path = object_key(path)?.to_owned();
                let driver = d.blocking()?;
                let client = driver.inner().clone();
                driver
                    .bridge()
                    .block_on(async move { client.temporary_url(&path, expires_in).await })
                    .map_err(|e| e.to_string())
            }
        }
    }

    /// Sign a GET request without blocking the calling executor.
    pub async fn temporary_url_async(
        &self,
        path: &str,
        expires_in: Duration,
    ) -> Result<Option<String>, String> {
        #[cfg(not(feature = "s3"))]
        let _ = expires_in;
        match self.backend()? {
            Backend::Local(_) => {
                let path = path.to_owned();
                self.local_async(move |d| d.resolve(&path, false).map(|_| None))
                    .await
            }
            #[cfg(feature = "s3")]
            Backend::S3(d) => d
                .client
                .temporary_url(object_key(path)?, expires_in)
                .await
                .map_err(|e| e.to_string()),
        }
    }

    /// List local directories recursively. Object storage has no regular directories.
    pub fn directories(&self) -> Result<Vec<String>, String> {
        self.local(|disk| disk.list("", true))
    }

    /// Copy a local file.
    pub fn copy(&self, from: &str, to: &str) -> Result<(), String> {
        self.local(|disk| disk.put(to, &disk.get(from)?))
    }

    /// Move a local file.
    pub fn move_file(&self, from: &str, to: &str) -> Result<(), String> {
        self.local(|disk| disk.move_file(from, to))
    }

    /// Prepend bytes to a local file, creating it if missing.
    pub fn prepend(&self, path: &str, data: Vec<u8>) -> Result<(), String> {
        self.local(|disk| disk.extend_file(path, data, true))
    }

    /// Append bytes to a local file, creating it if missing.
    pub fn append(&self, path: &str, data: Vec<u8>) -> Result<(), String> {
        self.local(|disk| disk.extend_file(path, data, false))
    }
}

struct LocalDisk {
    root: PathBuf,
    canonical: bool,
    operations: Mutex<()>,
}

impl LocalDisk {
    fn new(root: PathBuf, canonical: bool) -> Self {
        Self {
            root,
            canonical,
            operations: Mutex::new(()),
        }
    }

    fn resolve(&self, path: &str, allow_root: bool) -> Result<PathBuf, String> {
        if path.contains(['\\', '\0']) || (cfg!(windows) && path.contains(':')) {
            return Err(format!("Invalid storage path: {path:?}"));
        }
        // Named roots are canonicalized once at registration. Refuse a root
        // that now resolves elsewhere or has been removed.
        if self.canonical && self.root.canonicalize().ok().as_ref() != Some(&self.root) {
            return Err("Configured storage root is no longer available".into());
        }

        // Retain the default disk's existing leading-slash shorthand.
        let key = if self.canonical {
            path
        } else {
            path.trim_start_matches('/')
        };
        let mut full = self.root.clone();
        for component in Path::new(key).components() {
            match component {
                Component::CurDir => continue,
                Component::Normal(part) => {
                    if cfg!(windows) && part.to_string_lossy().ends_with(['.', ' ']) {
                        return Err(format!("Invalid storage path: {path:?}"));
                    }
                    full.push(part);
                }
                _ => return Err(format!("Invalid storage path: {path:?}")),
            }

            match fs::symlink_metadata(&full) {
                Ok(metadata) if !(metadata.is_file() || metadata.is_dir()) => {
                    return Err(format!("Unsupported storage path: {path:?}"));
                }
                Ok(_) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error.to_string()),
            }
        }

        if !allow_root && full == self.root {
            return Err(format!("Invalid storage path: {path:?}"));
        }
        Ok(full)
    }

    fn put(&self, path: &str, contents: &[u8]) -> Result<(), String> {
        let full = self.resolve(path, false)?;
        let parent = full.parent().expect("a resolved file has a parent");
        fs::create_dir_all(parent)
            .map_err(|error| format!("Failed to create directory {parent:?}: {error}"))?;
        let temporary = parent.join(format!(".rf-storage-{}", uuid::Uuid::new_v4()));
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .map_err(|error| file_error("write", path, error))?;
        let written = file
            .write_all(contents)
            .and_then(|_| match fs::metadata(&full) {
                Ok(metadata) => file.set_permissions(metadata.permissions()),
                Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error),
            });
        drop(file);
        let result = written.and_then(|_| fs::rename(&temporary, &full));
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result.map_err(|error| file_error("write", path, error))
    }

    fn get(&self, path: &str) -> Result<Vec<u8>, String> {
        let full = self.resolve(path, false)?;
        fs::read(full).map_err(|error| file_error("read", path, error))
    }

    fn get_bounded(&self, path: &str, limit: usize) -> Result<Vec<u8>, String> {
        let full = self.resolve(path, false)?;
        let file = fs::File::open(full).map_err(|e| file_error("read", path, e))?;
        let mut data = Vec::new();
        file.take((limit as u64).saturating_add(1))
            .read_to_end(&mut data)
            .map_err(|e| file_error("read", path, e))?;
        if data.len() > limit {
            return Err("File exceeds the configured byte limit".into());
        }
        Ok(data)
    }

    fn exists(&self, path: &str) -> Result<bool, String> {
        let full = self.resolve(path, false)?;
        match fs::metadata(full) {
            Ok(metadata) => Ok(metadata.is_file()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
            Err(error) => Err(file_error("stat", path, error)),
        }
    }

    fn delete(&self, path: &str) -> Result<(), String> {
        let full = self.resolve(path, false)?;
        fs::remove_file(full).map_err(|error| file_error("delete", path, error))
    }

    fn size(&self, path: &str) -> Result<u64, String> {
        let full = self.resolve(path, false)?;
        fs::metadata(full)
            .map(|metadata| metadata.len())
            .map_err(|error| file_error("stat", path, error))
    }

    fn move_file(&self, from: &str, to: &str) -> Result<(), String> {
        let source = self.resolve(from, false)?;
        let destination = self.resolve(to, false)?;
        if source == destination {
            return self.get(from).map(|_| ());
        }
        self.put(to, &self.get(from)?)?;
        self.delete(from)
    }

    fn extend_file(&self, path: &str, data: Vec<u8>, prepend: bool) -> Result<(), String> {
        let full = self.resolve(path, false)?;
        let contents = match fs::read(&full) {
            Ok(contents) => contents,
            Err(error) if error.kind() == ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(file_error("read", path, error)),
        };
        let (mut first, second) = if prepend {
            (data, contents)
        } else {
            (contents, data)
        };
        first.extend(second);
        self.put(path, &first)
    }

    fn list(&self, directory: &str, directories: bool) -> Result<Vec<String>, String> {
        let dir = self.resolve(directory, true)?;
        let mut pending = vec![dir];
        let mut keys = Vec::new();
        while let Some(dir) = pending.pop() {
            let entries = match fs::read_dir(dir) {
                Ok(entries) => entries,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(file_error("list", directory, error)),
            };
            for entry in entries {
                let entry = entry.map_err(|error| file_error("list", directory, error))?;
                let kind = entry
                    .file_type()
                    .map_err(|error| file_error("list", directory, error))?;
                let path = entry.path();
                if (directories && kind.is_dir()) || (!directories && kind.is_file()) {
                    if let Some(key) = path.strip_prefix(&self.root).ok().and_then(path_key) {
                        keys.push(key);
                    }
                }
                if kind.is_dir() {
                    pending.push(path);
                }
            }
        }
        Ok(keys)
    }
}

fn file_error(action: &str, path: &str, error: std::io::Error) -> String {
    if error.kind() == ErrorKind::NotFound {
        format!("File not found: {path}")
    } else {
        format!("Failed to {action} file {path}: {error}")
    }
}

fn path_key(path: &Path) -> Option<String> {
    let parts: Option<Vec<_>> = path
        .components()
        .map(|part| part.as_os_str().to_str())
        .collect();
    Some(parts?.join("/"))
}

fn missing_disk(name: &str) -> String {
    #[cfg(not(feature = "s3"))]
    if name.eq_ignore_ascii_case("s3") {
        return format!(
            "Storage disk {name:?} is not configured. Enable the `s3` feature for S3 storage"
        );
    }
    format!("Storage disk {name:?} is not configured")
}

/// Registry of local and object disks. The default disk has a filesystem root.
pub struct StorageManagerFacade {
    disks: HashMap<String, Arc<LocalDisk>>,
    #[cfg(feature = "s3")]
    objects: HashMap<String, Arc<ObjectDisk>>,
    disk: String,
}

impl StorageManagerFacade {
    /// Create a manager with the default local disk.
    pub fn new() -> Self {
        let root = std::env::var_os(STORAGE_ROOT_ENV)
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_STORAGE_ROOT));
        Self {
            disks: HashMap::from([("local".into(), Arc::new(LocalDisk::new(root, false)))]),
            disk: "local".to_string(),
            #[cfg(feature = "s3")]
            objects: HashMap::new(),
        }
    }

    /// Configure a named local disk. Existing handles keep their previous roots.
    pub fn configure_local_disk(
        &mut self,
        name: &str,
        root: impl AsRef<Path>,
    ) -> Result<(), String> {
        if name.trim().is_empty() {
            return Err("Storage disk name cannot be empty".into());
        }

        let root = root.as_ref();
        fs::create_dir_all(root)
            .map_err(|error| format!("Could not create root for storage disk {name:?}: {error}"))?;
        let root = root.canonicalize().map_err(|error| {
            format!("Could not resolve root for storage disk {name:?}: {error}")
        })?;
        if let Some(disk) = self.disks.get(name) {
            if disk.canonical && disk.root == root {
                return Ok(());
            }
        }
        #[cfg(feature = "s3")]
        self.objects.remove(name);
        self.disks
            .insert(name.into(), Arc::new(LocalDisk::new(root, true)));
        Ok(())
    }

    #[cfg(feature = "s3")]
    pub(crate) fn register_s3(&mut self, name: &str, disk: ObjectDisk) -> Result<(), String> {
        if name.trim().is_empty() || name == self.disk {
            return Err("S3 requires a name distinct from the default local disk".into());
        }
        self.disks.remove(name);
        self.objects.insert(name.to_owned(), Arc::new(disk));
        Ok(())
    }

    /// Return a handle without changing the default disk.
    pub fn disk(&self, name: &str) -> StorageDisk {
        let disk = self.disks.get(name).cloned().map(Backend::Local);
        #[cfg(feature = "s3")]
        let disk = disk.or_else(|| self.objects.get(name).cloned().map(Backend::S3));
        StorageDisk {
            disk: disk.ok_or_else(|| missing_disk(name)),
        }
    }

    /// Get the active default disk name.
    pub fn disk_name(&self) -> &str {
        &self.disk
    }

    /// Select a local default. An unknown or remote name leaves the default unchanged.
    pub fn set_disk(&mut self, disk: String) -> Result<(), String> {
        #[cfg(feature = "s3")]
        if self.objects.contains_key(&disk) {
            return Err("The default storage disk must be local".into());
        }
        if !self.disks.contains_key(&disk) {
            return Err(missing_disk(&disk));
        }
        self.disk = disk;
        Ok(())
    }

    /// Get the current default disk's root.
    pub fn root(&self) -> &Path {
        &self.disks[&self.disk].root
    }

    /// Set the current default disk's root.
    pub fn set_root(&mut self, root: impl Into<PathBuf>) {
        self.disks.insert(
            self.disk.clone(),
            Arc::new(LocalDisk::new(root.into(), false)),
        );
    }

    fn default_disk(&self) -> StorageDisk {
        self.disk(&self.disk)
    }

    /// Write a file to the default disk.
    pub fn put(&mut self, path: &str, contents: Vec<u8>) -> Result<(), String> {
        self.default_disk().put(path, contents)
    }

    /// Read a file on the default disk.
    pub fn get(&self, path: &str) -> Result<Vec<u8>, String> {
        self.default_disk().get(path)
    }

    /// Check for a file on the default disk.
    pub fn exists(&self, path: &str) -> bool {
        self.default_disk().exists(path).unwrap_or(false)
    }

    /// Delete a file from the default disk.
    pub fn delete(&mut self, path: &str) -> Result<(), String> {
        self.default_disk().delete(path)
    }

    /// Get the file size on the default disk.
    pub fn size(&self, path: &str) -> Result<u64, String> {
        self.default_disk().size(path)
    }

    /// List all files on the default disk.
    pub fn files(&self) -> Vec<String> {
        self.default_disk().files().unwrap_or_default()
    }

    /// List files under a directory on the default disk.
    pub fn files_in(&self, directory: &str) -> Vec<String> {
        self.default_disk().files_in(directory).unwrap_or_default()
    }

    /// List all directories on the default disk.
    pub fn directories(&self) -> Vec<String> {
        self.default_disk().directories().unwrap_or_default()
    }

    /// Copy a file within the default disk.
    pub fn copy(&mut self, from: &str, to: &str) -> Result<(), String> {
        self.default_disk().copy(from, to)
    }

    /// Move a file within the default disk.
    pub fn move_file(&mut self, from: &str, to: &str) -> Result<(), String> {
        self.default_disk().move_file(from, to)
    }

    /// Prepend bytes to a file on the default disk.
    pub fn prepend(&mut self, path: &str, data: Vec<u8>) -> Result<(), String> {
        self.default_disk().prepend(path, data)
    }

    /// Append bytes to a file on the default disk.
    pub fn append(&mut self, path: &str, data: Vec<u8>) -> Result<(), String> {
        self.default_disk().append(path, data)
    }
}

impl Default for StorageManagerFacade {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(feature = "s3"))]
    #[tokio::test]
    async fn unavailable_s3_disk_never_uses_the_local_root() {
        let root = tempfile::tempdir().unwrap();
        let mut registry = StorageManagerFacade::new();
        registry.set_root(root.path());
        registry.put("report.txt", b"local".to_vec()).unwrap();

        let remote = registry.disk("s3");
        assert!(registry
            .set_disk("s3".into())
            .unwrap_err()
            .contains("`s3` feature"));
        assert_eq!(registry.disk_name(), "local");
        assert!(remote
            .check_async()
            .await
            .unwrap_err()
            .contains("`s3` feature"));
        assert!(remote.get("report.txt").is_err());
        assert!(remote.put("report.txt", b"remote".to_vec()).is_err());
        assert!(remote.put_async("other.txt", vec![1]).await.is_err());
        assert!(remote.delete_async("report.txt").await.is_err());
        assert!(remote
            .temporary_url("report.txt", Duration::from_secs(60))
            .is_err());

        assert_eq!(registry.get("report.txt").unwrap(), b"local");
        assert!(!root.path().join("other.txt").exists());
        let local = registry.disk("local");
        assert_eq!(local.get_async("report.txt").await.unwrap(), b"local");
        assert_eq!(
            local
                .temporary_url_async("report.txt", Duration::from_secs(60))
                .await
                .unwrap(),
            None
        );
    }

    #[test]
    fn named_disk_is_persistent_and_handles_keep_their_configured_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("uploads");
        {
            let mut registry = StorageManagerFacade::new();
            registry.configure_local_disk("uploads", &root).unwrap();
            registry
                .disk("uploads")
                .put("file.txt", b"first".to_vec())
                .unwrap();
        }

        let mut registry = StorageManagerFacade::new();
        registry.configure_local_disk("uploads", &root).unwrap();
        let original = registry.disk("uploads");
        assert_eq!(original.get_string("file.txt").unwrap(), "first");

        assert!(registry
            .configure_local_disk("uploads", root.join("file.txt"))
            .is_err());
        assert_eq!(
            registry.disk("uploads").get_string("file.txt").unwrap(),
            "first"
        );
        registry
            .configure_local_disk("uploads", temp.path().join("new"))
            .unwrap();
        let replacement = registry.disk("uploads");
        assert!(!replacement.exists("file.txt").unwrap());
        replacement.put("file.txt", b"second".to_vec()).unwrap();
        assert_eq!(original.get_string("file.txt").unwrap(), "first");
        assert_eq!(replacement.get_string("file.txt").unwrap(), "second");

        registry.set_disk("uploads".into()).unwrap();
        assert!(registry.set_disk("missing".into()).is_err());
        assert_eq!(registry.get("file.txt").unwrap(), b"second");
    }

    #[test]
    fn concurrent_handles_to_the_same_disk_preserve_appends() {
        let temp = tempfile::tempdir().unwrap();
        let mut registry = StorageManagerFacade::new();
        registry
            .configure_local_disk("uploads", temp.path())
            .unwrap();

        std::thread::scope(|scope| {
            for byte in [b'a', b'b', b'c', b'd'] {
                let disk = registry.disk("uploads");
                scope.spawn(move || {
                    for _ in 0..20 {
                        disk.append("log", vec![byte]).unwrap();
                    }
                });
            }
        });

        let mut contents = registry.disk("uploads").get("log").unwrap();
        contents.sort_unstable();
        assert_eq!(
            contents,
            [b'a'; 20]
                .into_iter()
                .chain([b'b'; 20])
                .chain([b'c'; 20])
                .chain([b'd'; 20])
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn named_disk_requires_a_relative_file_key() {
        let temp = tempfile::tempdir().unwrap();
        let mut registry = StorageManagerFacade::new();
        registry
            .configure_local_disk("uploads", temp.path())
            .unwrap();
        let disk = registry.disk("uploads");

        for key in [
            "",
            ".",
            "/absolute.txt",
            "../escape.txt",
            "nested/../escape",
            r"..\escape",
        ] {
            assert!(disk.put(key, vec![1]).is_err(), "{key:?}");
        }

        disk.put("nested/report..txt", vec![1]).unwrap();
        assert_eq!(disk.files().unwrap(), ["nested/report..txt"]);
    }

    #[cfg(unix)]
    #[test]
    fn local_disks_reject_symlinks_in_existing_and_missing_paths() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("disk");
        let outside = temp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("secret"), b"protected").unwrap();

        let mut registry = StorageManagerFacade::new();
        registry.set_root(&root);
        registry.configure_local_disk("uploads", &root).unwrap();
        let disk = registry.disk("uploads");
        symlink(&outside, root.join("linked-dir")).unwrap();
        symlink(outside.join("secret"), root.join("linked-file")).unwrap();
        symlink(outside.join("missing"), root.join("dangling")).unwrap();

        assert!(disk.get("linked-file").is_err());
        assert!(disk.put("linked-dir/new/z", vec![1]).is_err());
        assert!(disk.put("dangling", vec![1]).is_err());
        assert!(disk.delete("linked-dir/secret").is_err());
        assert!(disk.files().unwrap().is_empty());
        assert!(disk.directories().unwrap().is_empty());
        assert!(registry.put("linked-dir/new/z", vec![1]).is_err());
        assert_eq!(fs::read(outside.join("secret")).unwrap(), b"protected");
        assert!(!outside.join("new").exists());
        assert!(!outside.join("missing").exists());
    }

    fn temp_manager() -> StorageManagerFacade {
        let dir = std::env::temp_dir().join(format!(
            "rf_storage_mgr_{}_{}",
            std::process::id(),
            // unique per test to avoid cross-test interference
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut m = StorageManagerFacade::new();
        m.set_root(&dir);
        m
    }

    #[test]
    fn test_put_get_delete_on_disk() {
        let mut m = temp_manager();
        let root = m.root().to_path_buf();

        m.put("docs/hello.txt", b"hi".to_vec()).unwrap();

        // Actually on disk.
        assert!(root.join("docs").join("hello.txt").is_file());
        assert!(m.exists("docs/hello.txt"));
        assert_eq!(m.get("docs/hello.txt").unwrap(), b"hi");
        assert_eq!(m.size("docs/hello.txt").unwrap(), 2);

        m.delete("docs/hello.txt").unwrap();
        assert!(!m.exists("docs/hello.txt"));
        assert!(!root.join("docs").join("hello.txt").exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn test_missing_file_errors() {
        let m = temp_manager();
        assert!(m.get("nope.txt").is_err());
        assert!(!m.exists("nope.txt"));
        let _ = std::fs::remove_dir_all(m.root());
    }

    #[test]
    fn test_path_traversal_rejected() {
        let mut m = temp_manager();
        assert!(m.put("../escape.txt", b"x".to_vec()).is_err());
        assert!(m.get("../../etc/passwd").is_err());
        let _ = std::fs::remove_dir_all(m.root());
    }

    #[test]
    fn test_files_listing() {
        let mut m = temp_manager();
        m.put("a.txt", b"1".to_vec()).unwrap();
        m.put("sub/b.txt", b"2".to_vec()).unwrap();

        let mut files = m.files();
        files.sort();
        assert_eq!(files, vec!["a.txt".to_string(), "sub/b.txt".to_string()]);

        let in_sub = m.files_in("sub");
        assert_eq!(in_sub, vec!["sub/b.txt".to_string()]);

        assert_eq!(m.directories(), vec!["sub".to_string()]);
        let _ = std::fs::remove_dir_all(m.root());
    }

    #[test]
    fn test_copy_move_append_prepend() {
        let mut m = temp_manager();
        m.put("src.txt", b"data".to_vec()).unwrap();

        m.copy("src.txt", "copy.txt").unwrap();
        assert_eq!(m.get("copy.txt").unwrap(), b"data");
        assert!(m.exists("src.txt"));

        m.move_file("src.txt", "moved.txt").unwrap();
        assert!(!m.exists("src.txt"));
        assert_eq!(m.get("moved.txt").unwrap(), b"data");

        m.append("moved.txt", b"!".to_vec()).unwrap();
        m.prepend("moved.txt", b">".to_vec()).unwrap();
        assert_eq!(m.get("moved.txt").unwrap(), b">data!");

        let _ = std::fs::remove_dir_all(m.root());
    }
}
