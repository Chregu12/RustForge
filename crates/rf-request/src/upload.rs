//! In-flight uploaded file, parsed from a `multipart/form-data` request body.
//!
//! Unlike a stored file, this holds the raw bytes still in memory so the handler
//! can inspect and then persist them with [`UploadedFile::store`].

use bytes::Bytes;
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

/// A file received on a `multipart/form-data` request, before it is stored.
#[derive(Debug, Clone)]
pub struct UploadedFile {
    /// The form field name this file was uploaded under (e.g. `"image"`).
    field: String,
    /// The client-provided original filename (e.g. `"photo.png"`), if any.
    filename: Option<String>,
    /// The declared MIME type (e.g. `"image/png"`), if any.
    content_type: Option<String>,
    /// The raw file bytes.
    bytes: Bytes,
}

impl UploadedFile {
    /// Construct an uploaded file (used by the request extractor).
    pub fn new(
        field: impl Into<String>,
        filename: Option<String>,
        content_type: Option<String>,
        bytes: Bytes,
    ) -> Self {
        Self {
            field: field.into(),
            filename,
            content_type,
            bytes,
        }
    }

    /// The form field name.
    pub fn field(&self) -> &str {
        &self.field
    }

    /// The original client filename, if provided.
    pub fn filename(&self) -> Option<&str> {
        self.filename.as_deref()
    }

    /// The declared MIME type, if provided.
    pub fn content_type(&self) -> Option<&str> {
        self.content_type.as_deref()
    }

    /// The size of the file in bytes.
    pub fn size(&self) -> usize {
        self.bytes.len()
    }

    /// The raw file bytes.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The file extension derived from the original filename, if any.
    pub fn extension(&self) -> Option<&str> {
        self.filename
            .as_deref()
            .and_then(|f| Path::new(f).extension())
            .and_then(|e| e.to_str())
    }

    /// Create a new file in a trusted storage directory.
    ///
    /// Uses the basename of the client filename or the field name if no filename
    /// was supplied. Returns [`io::ErrorKind::AlreadyExists`] for collisions.
    /// Prefer [`Self::store_as`] with a server-generated name.
    pub fn store(&self, dir: impl AsRef<Path>) -> io::Result<PathBuf> {
        let name = self
            .filename()
            .unwrap_or_else(|| self.field())
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or_default();
        self.store_as(dir, name)
    }

    /// Create a new file under an application-selected name in a trusted directory.
    ///
    /// The name must be one filename component. Existing files and symlinks are
    /// left intact, including when multiple uploads choose the same name. The
    /// application controls the directory and validates the bytes before storing.
    pub fn store_as(&self, dir: impl AsRef<Path>, name: &str) -> io::Result<PathBuf> {
        let stem = name
            .split('.')
            .next()
            .unwrap_or_default()
            .trim_end_matches(' ')
            .to_ascii_uppercase();
        let numbered_device = stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|number| {
                matches!(
                    number,
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            });
        if name.is_empty()
            || name.ends_with([' ', '.'])
            || name
                .chars()
                .any(|c| c.is_control() || "/\\:<>\"|?*".contains(c))
            || matches!(
                stem.as_str(),
                "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
            )
            || numbered_device
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Upload destination must be one portable filename",
            ));
        }

        let dir = dir.as_ref();
        fs::create_dir_all(dir)?;
        let path = dir.join(name);
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        if let Err(error) = file.write_all(&self.bytes) {
            drop(file);
            let _ = fs::remove_file(&path);
            return Err(error);
        }
        Ok(path)
    }
}
