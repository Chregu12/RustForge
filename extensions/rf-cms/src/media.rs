//! Media library for file and image management

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use image::{imageops::FilterType, ImageFormat};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::fs;
use uuid::Uuid;

use crate::{CmsError, CmsResult};

/// Media file information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaFile {
    /// Unique file ID
    pub id: String,

    /// Original filename
    pub filename: String,

    /// File path (relative to storage root)
    pub path: String,

    /// MIME type
    pub mime_type: String,

    /// File size in bytes
    pub size: u64,

    /// SHA256 hash
    pub hash: String,

    /// Image dimensions (if applicable)
    pub dimensions: Option<(u32, u32)>,

    /// Upload timestamp
    pub uploaded_at: DateTime<Utc>,

    /// Metadata
    pub metadata: serde_json::Value,
}

/// Storage backend trait
#[async_trait]
pub trait StorageBackend: Send + Sync {
    /// Store a file
    async fn store(&self, path: &str, data: &[u8]) -> CmsResult<()>;

    /// Retrieve a file
    async fn retrieve(&self, path: &str) -> CmsResult<Vec<u8>>;

    /// Delete a file
    async fn delete(&self, path: &str) -> CmsResult<()>;

    /// Check if file exists
    async fn exists(&self, path: &str) -> CmsResult<bool>;

    /// Get file URL
    fn url(&self, path: &str) -> String;
}

/// Local filesystem storage
pub struct LocalStorage {
    base_path: PathBuf,
    base_url: String,
}

impl LocalStorage {
    pub fn new<P: AsRef<Path>>(base_path: P, base_url: impl Into<String>) -> Self {
        Self {
            base_path: base_path.as_ref().to_path_buf(),
            base_url: base_url.into(),
        }
    }

    // The storage root must be application-owned. Do not follow links inside
    // it or interpret a platform-specific path supplied as an object key.
    async fn resolve(&self, key: &str) -> CmsResult<PathBuf> {
        let mut path = self.base_path.clone();
        for part in key.split('/') {
            let stem = part
                .split('.')
                .next()
                .unwrap_or_default()
                .trim_end()
                .to_ascii_uppercase();
            let device = matches!(
                stem.as_str(),
                "AUX" | "CON" | "NUL" | "PRN" | "CONIN$" | "CONOUT$"
            ) || stem
                .strip_prefix("COM")
                .or_else(|| stem.strip_prefix("LPT"))
                .is_some_and(|number| {
                    matches!(
                        number,
                        "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                    )
                });
            if part.is_empty()
                || part.ends_with(['.', ' '])
                || device
                || part.contains(['\\', ':', '*', '?', '<', '>', '"', '|'])
                || part.chars().any(char::is_control)
            {
                return Err(CmsError::StorageError("Invalid media key".into()));
            }
            path.push(part);
            match fs::symlink_metadata(&path).await {
                Ok(metadata) => {
                    #[cfg(windows)]
                    let linked = {
                        use std::os::windows::fs::MetadataExt;
                        metadata.file_attributes() & 0x400 != 0
                    };
                    #[cfg(not(windows))]
                    let linked = metadata.is_symlink();
                    if linked {
                        return Err(CmsError::StorageError("Media key contains a link".into()));
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(path)
    }
}

#[async_trait]
impl StorageBackend for LocalStorage {
    async fn store(&self, path: &str, data: &[u8]) -> CmsResult<()> {
        let full_path = self.resolve(path).await?;

        // Create parent directories
        if let Some(parent) = full_path.parent() {
            fs::create_dir_all(parent).await?;
        }

        // Wait for the complete filesystem write, including deferred errors.
        fs::write(&full_path, data).await?;
        Ok(())
    }

    async fn retrieve(&self, path: &str) -> CmsResult<Vec<u8>> {
        let full_path = self.resolve(path).await?;
        let data = fs::read(&full_path).await?;
        Ok(data)
    }

    async fn delete(&self, path: &str) -> CmsResult<()> {
        let full_path = self.resolve(path).await?;
        fs::remove_file(&full_path).await?;
        Ok(())
    }

    async fn exists(&self, path: &str) -> CmsResult<bool> {
        Ok(fs::try_exists(self.resolve(path).await?).await?)
    }

    fn url(&self, path: &str) -> String {
        format!("{}/{}", self.base_url.trim_end_matches('/'), path)
    }
}

/// Media library manager
pub struct MediaLibrary {
    storage: Arc<dyn StorageBackend>,
}

impl MediaLibrary {
    /// Create a new media library with local storage
    pub fn new<P: AsRef<Path>>(storage_path: P) -> Self {
        let storage = LocalStorage::new(storage_path, "/media");
        Self::with_storage(Arc::new(storage))
    }

    /// Create with custom storage. Backends must support nested keys and
    /// read-after-write for both media bytes and the extension index.
    pub fn with_storage(storage: Arc<dyn StorageBackend>) -> Self {
        Self { storage }
    }

    /// Upload a file
    pub async fn upload(&self, filename: &str, data: Vec<u8>) -> CmsResult<MediaFile> {
        let id = Uuid::new_v4().to_string();

        // Calculate hash
        let mut hasher = Sha256::new();
        hasher.update(&data);
        let hash = hex::encode(hasher.finalize());

        // Detect MIME type
        let mime_type = mime_guess::from_path(filename)
            .first_or_octet_stream()
            .to_string();

        // Determine storage path
        let extension = Path::new(filename)
            .extension()
            .and_then(|e| e.to_str())
            .filter(|ext| Self::valid_extension(ext))
            .unwrap_or("bin");

        let path = format!("{}/{}.{}", &id[..2], id, extension);

        // Process image if applicable
        let dimensions = if mime_type.starts_with("image/") {
            self.get_image_dimensions(&data).ok()
        } else {
            None
        };

        // Store file
        self.storage.store(&path, &data).await?;

        // Publish the lookup only after the bytes have been written. Store
        // just the extension, never an arbitrary path or original filename.
        if let Err(error) = self
            .storage
            .store(&Self::index_key(&id), extension.as_bytes())
            .await
        {
            let _ = self.storage.delete(&path).await;
            return Err(error);
        }

        Ok(MediaFile {
            id,
            filename: filename.to_string(),
            path: path.clone(),
            mime_type,
            size: data.len() as u64,
            hash,
            dimensions,
            uploaded_at: Utc::now(),
            metadata: serde_json::json!({}),
        })
    }

    /// Get file by ID
    pub async fn get(&self, file_id: &str) -> CmsResult<Vec<u8>> {
        // Find file by ID (simplified - in production, use database lookup)
        let path = self.resolve_path(file_id).await?;
        self.storage.retrieve(&path).await
    }

    /// Delete file
    pub async fn delete(&self, file_id: &str) -> CmsResult<()> {
        let path = self.resolve_path(file_id).await?;
        if self.storage.exists(&path).await? {
            self.storage.delete(&path).await?;
        }
        self.storage.delete(&Self::index_key(file_id)).await
    }

    /// Get file URL
    pub async fn url(&self, file_id: &str) -> String {
        if let Ok(path) = self.resolve_path(file_id).await {
            self.storage.url(&path)
        } else {
            String::new()
        }
    }

    /// Generate thumbnail
    pub async fn thumbnail(&self, file_id: &str, width: u32, height: u32) -> CmsResult<MediaFile> {
        // Get original image
        let data = self.get(file_id).await?;

        // Load image
        let img =
            image::load_from_memory(&data).map_err(|e| CmsError::ImageError(e.to_string()))?;

        // Resize
        let thumb = img.resize(width, height, FilterType::Lanczos3);

        // Encode as JPEG
        let mut buffer = Vec::new();
        thumb
            .write_to(&mut std::io::Cursor::new(&mut buffer), ImageFormat::Jpeg)
            .map_err(|e| CmsError::ImageError(e.to_string()))?;

        // Upload thumbnail
        let thumb_filename = format!("thumb_{}x{}_{}.jpg", width, height, file_id);
        self.upload(&thumb_filename, buffer).await
    }

    /// Crop image
    pub async fn crop(
        &self,
        file_id: &str,
        x: u32,
        y: u32,
        width: u32,
        height: u32,
    ) -> CmsResult<MediaFile> {
        let data = self.get(file_id).await?;

        let img =
            image::load_from_memory(&data).map_err(|e| CmsError::ImageError(e.to_string()))?;

        let cropped = img.crop_imm(x, y, width, height);

        let mut buffer = Vec::new();
        cropped
            .write_to(&mut std::io::Cursor::new(&mut buffer), ImageFormat::Jpeg)
            .map_err(|e| CmsError::ImageError(e.to_string()))?;

        let crop_filename = format!("crop_{}x{}_{}x{}_{}.jpg", x, y, width, height, file_id);
        self.upload(&crop_filename, buffer).await
    }

    /// Get image dimensions
    fn get_image_dimensions(&self, data: &[u8]) -> CmsResult<(u32, u32)> {
        let img = image::load_from_memory(data).map_err(|e| CmsError::ImageError(e.to_string()))?;

        Ok((img.width(), img.height()))
    }

    fn index_key(id: &str) -> String {
        format!(".rf-index/{}/{id}", &id[..2])
    }

    fn valid_extension(extension: &str) -> bool {
        (1..=32).contains(&extension.len()) && extension.bytes().all(|b| b.is_ascii_alphanumeric())
    }

    async fn resolve_path(&self, file_id: &str) -> CmsResult<String> {
        if !Uuid::try_parse(file_id).is_ok_and(|id| id.to_string() == file_id) {
            return Err(CmsError::MediaError("Invalid media ID".into()));
        }
        let bytes = self.storage.retrieve(&Self::index_key(file_id)).await?;
        let extension = std::str::from_utf8(&bytes)
            .ok()
            .filter(|ext| Self::valid_extension(ext))
            .ok_or_else(|| CmsError::MediaError("Invalid media index".into()))?;
        Ok(format!("{}/{}.{}", &file_id[..2], file_id, extension))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::DynamicImage;
    use tempfile::TempDir;

    #[tokio::test]
    async fn test_local_storage() {
        let temp_dir = TempDir::new().unwrap();
        let storage = LocalStorage::new(temp_dir.path(), "/media");

        // Store file
        let data = b"Hello, World!";
        storage.store("test.txt", data).await.unwrap();

        // Retrieve file
        let retrieved = storage.retrieve("test.txt").await.unwrap();
        assert_eq!(retrieved, data);

        // Check exists
        assert!(storage.exists("test.txt").await.unwrap());

        // Delete file
        storage.delete("test.txt").await.unwrap();
        assert!(!storage.exists("test.txt").await.unwrap());
    }

    #[tokio::test]
    async fn test_media_upload() {
        let temp_dir = TempDir::new().unwrap();
        let media = MediaLibrary::new(temp_dir.path());

        let data = b"Test file content".to_vec();
        let file = media.upload("test.txt", data).await.unwrap();

        assert_eq!(file.filename, "test.txt");
        assert_eq!(file.size, 17);
        assert!(!file.id.is_empty());
        assert!(!file.hash.is_empty());
    }

    #[tokio::test]
    async fn writes_are_visible_immediately_and_lookups_survive_restart() {
        let dir = TempDir::new().unwrap();
        let storage = LocalStorage::new(dir.path(), "/media");
        for size in [1, 2048, 256 * 1024, 3, 0] {
            let bytes = vec![42; size];
            storage.store("nested/post.txt", &bytes).await.unwrap();
            assert_eq!(storage.retrieve("nested/post.txt").await.unwrap(), bytes);
        }
        let first = MediaLibrary::new(dir.path());
        let file = first
            .upload("audio.mp3", b"payload".to_vec())
            .await
            .unwrap();
        drop(first);
        let second = MediaLibrary::new(dir.path());
        assert_eq!(second.get(&file.id).await.unwrap(), b"payload");
        assert_eq!(second.url(&file.id).await, format!("/media/{}", file.path));
        second.delete(&file.id).await.unwrap();
        assert!(second.get(&file.id).await.is_err());
        assert!(second.url(&file.id).await.is_empty());
        assert!(!storage.exists(&file.path).await.unwrap());
    }

    #[tokio::test]
    async fn keys_and_index_entries_must_remain_relative_to_media_storage() {
        let dir = TempDir::new().unwrap();
        let storage = LocalStorage::new(dir.path().join("media"), "/media");
        for key in [
            "",
            "/root",
            "../outside",
            "new/../../outside",
            "C:/data",
            r"a\b",
            "new/CON.txt",
            "Lpt1",
        ] {
            assert!(storage.store(key, b"invalid").await.is_err(), "{key}");
        }
        let library = MediaLibrary::new(dir.path());
        assert!(library.get("../other").await.is_err());
        let file = library.upload("cover.png", vec![1, 2]).await.unwrap();
        fs::write(
            dir.path().join(MediaLibrary::index_key(&file.id)),
            b"../other",
        )
        .await
        .unwrap();
        assert!(library.get(&file.id).await.is_err());
    }

    #[tokio::test]
    async fn test_image_upload_with_dimensions() {
        let temp_dir = TempDir::new().unwrap();
        let media = MediaLibrary::new(temp_dir.path());

        // Create a small test image (1x1 red pixel)
        let img =
            DynamicImage::ImageRgb8(image::RgbImage::from_pixel(1, 1, image::Rgb([255, 0, 0])));

        let mut buffer = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut buffer), ImageFormat::Png)
            .unwrap();

        let file = media.upload("test.png", buffer).await.unwrap();

        assert_eq!(file.filename, "test.png");
        assert!(file.mime_type.starts_with("image/"));
        assert_eq!(file.dimensions, Some((1, 1)));
    }

    #[tokio::test]
    async fn test_thumbnail_generation() {
        let temp_dir = TempDir::new().unwrap();
        let media = MediaLibrary::new(temp_dir.path());

        // Create a 100x100 test image
        let img = DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            100,
            100,
            image::Rgb([0, 255, 0]),
        ));

        let mut buffer = Vec::new();
        img.write_to(&mut std::io::Cursor::new(&mut buffer), ImageFormat::Png)
            .unwrap();

        let file = media.upload("original.png", buffer).await.unwrap();

        // Generate thumbnail
        let thumb = media.thumbnail(&file.id, 50, 50).await.unwrap();

        assert!(thumb.filename.contains("thumb"));
        assert_eq!(thumb.dimensions, Some((50, 50)));
    }

    #[test]
    fn test_hash_generation() {
        let data = b"Test data";
        let mut hasher = Sha256::new();
        hasher.update(data);
        let hash = hex::encode(hasher.finalize());

        assert_eq!(hash.len(), 64); // SHA256 is 64 hex characters
    }

    #[test]
    fn test_mime_type_detection() {
        let mime = mime_guess::from_path("test.jpg")
            .first_or_octet_stream()
            .to_string();

        assert_eq!(mime, "image/jpeg");

        let mime = mime_guess::from_path("test.pdf")
            .first_or_octet_stream()
            .to_string();

        assert_eq!(mime, "application/pdf");
    }
}
