//! File upload utilities for RustForge
//!
//! This crate provides file upload handling, validation, and image processing.

use axum::{
    extract::{multipart::MultipartError, Multipart},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use bytes::{Bytes, BytesMut};
use mime::Mime;
use serde::{Deserialize, Serialize};
use std::{
    io::Write,
    path::{Path, PathBuf},
};
use thiserror::Error;
const DEFAULT_MAX_SIZE: u64 = 10 * 1024 * 1024;

/// Upload errors
#[derive(Debug, Error)]
pub enum UploadError {
    #[error("Invalid MIME type: {0}")]
    InvalidMimeType(String),

    #[error("File too large: {0} bytes (max: {1} bytes)")]
    FileTooLarge(u64, u64),

    #[error("No file provided")]
    NoFile,

    #[error("Invalid upload filename")]
    InvalidFilename,

    #[error("Multipart request is too large")]
    MultipartBodyTooLarge,

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Multipart error: {0}")]
    Multipart(String),

    #[error("Image processing error: {0}")]
    ImageProcessing(String),
}

impl From<MultipartError> for UploadError {
    fn from(error: MultipartError) -> Self {
        match error.status() {
            StatusCode::PAYLOAD_TOO_LARGE => Self::MultipartBodyTooLarge,
            StatusCode::INTERNAL_SERVER_ERROR => Self::Io(std::io::Error::other(error)),
            _ => Self::Multipart(error.body_text()),
        }
    }
}

impl IntoResponse for UploadError {
    fn into_response(self) -> Response {
        let status = match self {
            Self::InvalidMimeType(_) => StatusCode::UNSUPPORTED_MEDIA_TYPE,
            Self::FileTooLarge(..) | Self::MultipartBodyTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::NoFile | Self::InvalidFilename | Self::Multipart(_) => StatusCode::BAD_REQUEST,
            Self::ImageProcessing(_) => StatusCode::UNPROCESSABLE_ENTITY,
            Self::Io(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                StatusCode::CONFLICT
            }
            Self::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        status.into_response()
    }
}

pub type UploadResult<T> = Result<T, UploadError>;

/// File upload configuration
#[derive(Debug, Clone)]
pub struct UploadConfig {
    /// Allowed client-declared MIME types (empty = allow all)
    pub allowed_mime_types: Vec<String>,
    /// Maximum file size in bytes. `None` leaves only the route's body limit.
    pub max_size: Option<u64>,
    /// Storage directory
    pub storage_dir: PathBuf,
}

impl Default for UploadConfig {
    fn default() -> Self {
        Self {
            allowed_mime_types: vec![],
            max_size: Some(DEFAULT_MAX_SIZE),
            storage_dir: PathBuf::from("uploads"),
        }
    }
}

/// Uploaded file information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UploadedFile {
    /// Name under which the file was stored.
    pub filename: String,
    /// Stored path
    pub path: PathBuf,
    /// File size in bytes
    pub size: u64,
    /// MIME type
    pub mime_type: String,
}

impl UploadedFile {
    /// Get the file extension
    pub fn extension(&self) -> Option<&str> {
        self.path.extension().and_then(|s| s.to_str())
    }
}

/// File upload handler
#[derive(Clone)]
pub struct FileUpload {
    filename: String,
    content: Bytes,
    mime_type: Mime,
}

impl FileUpload {
    /// Read the first multipart file with the default 10 MiB per-file limit.
    /// Configure Axum's route body limit separately to include multipart framing.
    pub async fn from_multipart(multipart: &mut Multipart) -> UploadResult<Self> {
        Self::read_multipart(multipart, Some(DEFAULT_MAX_SIZE), &[]).await
    }

    /// Read the first multipart file and enforce the configured limit while
    /// streaming. The declared MIME type is checked before buffering file bytes.
    pub async fn from_multipart_with_config(
        multipart: &mut Multipart,
        config: &UploadConfig,
    ) -> UploadResult<Self> {
        let allowed = config
            .allowed_mime_types
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        Self::read_multipart(multipart, config.max_size, &allowed).await
    }

    async fn read_multipart(
        multipart: &mut Multipart,
        limit: Option<u64>,
        allowed: &[&str],
    ) -> UploadResult<Self> {
        while let Some(mut field) = multipart.next_field().await? {
            let Some(filename) = field.file_name().filter(|name| !name.is_empty()) else {
                continue;
            };
            let mime_type = field
                .content_type()
                .and_then(|value| value.parse().ok())
                .unwrap_or(mime::APPLICATION_OCTET_STREAM);
            let upload = Self {
                filename: filename.to_owned(),
                content: Bytes::new(),
                mime_type,
            }
            .validate_mime_type(allowed)?;

            let mut content = BytesMut::new();
            while let Some(chunk) = field.chunk().await? {
                let size = (content.len() as u64).saturating_add(chunk.len() as u64);
                if let Some(maximum) = limit.filter(|maximum| size > *maximum) {
                    return Err(UploadError::FileTooLarge(size, maximum));
                }
                content.extend_from_slice(&chunk);
            }
            return Ok(Self {
                content: content.freeze(),
                ..upload
            });
        }
        Err(UploadError::NoFile)
    }

    /// Validate the MIME type declared by the multipart client.
    pub fn validate_mime_type(self, allowed: &[&str]) -> UploadResult<Self> {
        if allowed.is_empty() {
            return Ok(self);
        }

        let mime_str = self.mime_type.to_string();
        if allowed.iter().any(|&a| {
            if a.ends_with('/') {
                // Category match (e.g. "image/")
                mime_str.starts_with(a)
            } else {
                // Exact match (e.g. "image/jpeg")
                mime_str == a
            }
        }) {
            Ok(self)
        } else {
            Err(UploadError::InvalidMimeType(mime_str))
        }
    }

    /// Validate file size
    pub fn validate_max_size(self, max_bytes: u64) -> UploadResult<Self> {
        let size = self.content.len() as u64;
        if size > max_bytes {
            Err(UploadError::FileTooLarge(size, max_bytes))
        } else {
            Ok(self)
        }
    }

    /// Get file size
    pub fn size(&self) -> u64 {
        self.content.len() as u64
    }

    /// Get MIME type
    pub fn mime_type(&self) -> &Mime {
        &self.mime_type
    }

    /// Get filename
    pub fn filename(&self) -> &str {
        &self.filename
    }

    /// Access the bytes read from the multipart file.
    pub fn as_bytes(&self) -> &[u8] {
        &self.content
    }

    /// Store the file under a random name that includes its sanitized filename.
    pub async fn store<P: AsRef<Path>>(self, directory: P) -> UploadResult<UploadedFile> {
        let filename = safe_filename(&self.filename).unwrap_or_else(|_| "upload".to_owned());
        self.store_file(directory.as_ref(), filename, true).await
    }

    /// Store with a sanitized custom filename. An existing path is a conflict.
    pub async fn store_as<P: AsRef<Path>>(
        self,
        directory: P,
        filename: &str,
    ) -> UploadResult<UploadedFile> {
        self.store_file(directory.as_ref(), safe_filename(filename)?, false)
            .await
    }

    async fn store_file(
        self,
        directory: &Path,
        filename: String,
        randomize: bool,
    ) -> UploadResult<UploadedFile> {
        let directory = directory.to_owned();
        blocking(move || {
            store_file(
                &directory,
                filename,
                randomize,
                self.mime_type.to_string(),
                |file| {
                    file.write_all(&self.content)?;
                    Ok(())
                },
            )
        })
        .await
    }
}

async fn blocking<T: Send + 'static>(
    operation: impl FnOnce() -> UploadResult<T> + Send + 'static,
) -> UploadResult<T> {
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(std::io::Error::other)?
}

fn store_file(
    directory: &Path,
    filename: String,
    randomize: bool,
    mime_type: String,
    write: impl FnOnce(&mut std::fs::File) -> UploadResult<()>,
) -> UploadResult<UploadedFile> {
    const TEMP_PREFIX: &str = ".rf-upload-";
    std::fs::create_dir_all(directory)?;
    let mut temporary = tempfile::Builder::new()
        .prefix(TEMP_PREFIX)
        .rand_bytes(16)
        .tempfile_in(directory)?;
    let filename = if randomize {
        let suffix = temporary
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_prefix(TEMP_PREFIX))
            .ok_or_else(|| std::io::Error::other("temporary filename is unavailable"))?;
        format!("{suffix}_{filename}")
    } else {
        filename
    };
    let path = directory.join(&filename);
    write(temporary.as_file_mut())?;
    let size = temporary.as_file().metadata()?.len();
    temporary
        .persist_noclobber(&path)
        .map_err(|error| error.error)?;
    Ok(UploadedFile {
        filename,
        path,
        size,
        mime_type,
    })
}

fn safe_filename(filename: &str) -> UploadResult<String> {
    let name = sanitize_filename(filename);
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    let reserved = ["CON", "PRN", "AUX", "NUL"].contains(&stem.as_str())
        || ["COM", "LPT"].iter().any(|prefix| {
            stem.strip_prefix(prefix).is_some_and(|number| {
                matches!(number, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9")
            })
        });
    if name.is_empty() || name.ends_with('.') || name.len() > 220 || reserved {
        return Err(UploadError::InvalidFilename);
    }
    Ok(name)
}

fn sanitize_filename(filename: &str) -> String {
    filename
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Image processing (requires the `image-processing` feature).
#[cfg(feature = "image-processing")]
pub mod image_processing;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sanitize_filename() {
        assert_eq!(sanitize_filename("test.jpg"), "test.jpg");
        assert_eq!(sanitize_filename("test file.jpg"), "test_file.jpg");
        assert_eq!(
            sanitize_filename("../../../etc/passwd"),
            ".._.._.._etc_passwd"
        );
        assert_eq!(
            sanitize_filename("file with spaces.png"),
            "file_with_spaces.png"
        );
    }

    #[test]
    fn test_upload_config_default() {
        let config = UploadConfig::default();
        assert_eq!(config.max_size, Some(10 * 1024 * 1024));
        assert_eq!(config.storage_dir, PathBuf::from("uploads"));
    }

    #[test]
    fn test_uploaded_file_extension() {
        let file = UploadedFile {
            filename: "test.jpg".to_string(),
            path: PathBuf::from("uploads/test.jpg"),
            size: 1024,
            mime_type: "image/jpeg".to_string(),
        };

        assert_eq!(file.extension(), Some("jpg"));
    }

    #[tokio::test]
    async fn test_file_upload_validate_size() {
        let upload = FileUpload {
            filename: "test.txt".to_string(),
            content: Bytes::from(vec![0u8; 1000]),
            mime_type: mime::TEXT_PLAIN,
        };

        // Should pass
        let result = upload.clone().validate_max_size(2000);
        assert!(result.is_ok());

        // Should fail
        let result = upload.validate_max_size(500);
        assert!(result.is_err());
    }

    #[test]
    fn test_file_upload_validate_mime_type() {
        let upload = FileUpload {
            filename: "test.jpg".to_string(),
            content: Bytes::from(vec![]),
            mime_type: mime::IMAGE_JPEG,
        };

        // Should pass
        let result = upload.clone().validate_mime_type(&["image/"]);
        assert!(result.is_ok());

        // Should fail
        let result = upload.validate_mime_type(&["video/"]);
        assert!(result.is_err());
    }

    #[test]
    fn test_file_upload_size() {
        let upload = FileUpload {
            filename: "test.txt".to_string(),
            content: Bytes::from(vec![0u8; 1234]),
            mime_type: mime::TEXT_PLAIN,
        };

        assert_eq!(upload.size(), 1234);
    }

    #[test]
    fn test_file_upload_filename() {
        let upload = FileUpload {
            filename: "test.txt".to_string(),
            content: Bytes::from(vec![]),
            mime_type: mime::TEXT_PLAIN,
        };

        assert_eq!(upload.filename(), "test.txt");
    }

    #[test]
    fn test_file_upload_mime_type() {
        let upload = FileUpload {
            filename: "test.txt".to_string(),
            content: Bytes::from(vec![]),
            mime_type: mime::TEXT_PLAIN,
        };

        assert_eq!(*upload.mime_type(), mime::TEXT_PLAIN);
    }

    #[tokio::test]
    async fn test_store_file() {
        let temp_dir = tempfile::tempdir().unwrap();
        let upload = FileUpload {
            filename: "test.txt".to_string(),
            content: Bytes::from("Hello, World!"),
            mime_type: mime::TEXT_PLAIN,
        };

        let result = upload.store(temp_dir.path()).await;
        assert!(result.is_ok());

        let uploaded = result.unwrap();
        assert!(uploaded.path.exists());
        assert_eq!(uploaded.size, 13);
    }
}

#[cfg(feature = "storage-images")]
pub mod storage_images;
