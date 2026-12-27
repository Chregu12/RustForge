//! File & image validation rules for uploaded files.
//!
//! Unlike the other rules in this crate, these do **not** operate over the JSON
//! `Value` field map: an uploaded file lives outside that map (in the request's
//! multipart body). They instead inspect a file's *metadata* — its declared MIME
//! type and byte size — and are wired by the `validate!` macro against the
//! current request's `rf_request::file(name)`.
//!
//! They are deliberately framework-agnostic (they take `Option<&str>` /`usize`
//! rather than a concrete `UploadedFile`) so that `rf-validation` need not depend
//! on `rf-request` — `rf-request` already depends on `rf-validation`, and the
//! reverse would be a cycle.

/// Byte-size helper: `kb(1)` is `1024` bytes.
///
/// Exists because `1.kb` / `5.mb` do not lex as a single token, so the size DSL
/// spells limits as calls: `max(mb(5))`, `min(kb(1))`.
pub const fn kb(n: u64) -> u64 {
    n * 1024
}

/// Byte-size helper: `mb(5)` is `5 * 1024 * 1024` bytes.
pub const fn mb(n: u64) -> u64 {
    n * 1024 * 1024
}

/// Requires the value to be an image upload (a `image/*` MIME type).
pub struct ImageRule;

impl Default for ImageRule {
    fn default() -> Self {
        Self
    }
}

impl ImageRule {
    /// Construct the rule.
    pub fn new() -> Self {
        Self
    }

    /// Check a file's declared content type. `Ok(())` when it is an image.
    pub fn check(&self, content_type: Option<&str>) -> Result<(), String> {
        match content_type {
            Some(ct) if ct.trim().to_ascii_lowercase().starts_with("image/") => Ok(()),
            Some(ct) => Err(format!(
                "This field must be an image (got content type `{}`)",
                ct.trim()
            )),
            None => Err("This field must be an image (no content type provided)".to_string()),
        }
    }
}

/// Restricts an upload to an explicit allow-list of MIME types.
///
/// Matching is case-insensitive. Each allowed entry matches either the full MIME
/// type (`image/png`) or, when written as a bare group (`image`), any subtype of
/// that group (`image/*`).
pub struct MimeRule {
    allowed: Vec<String>,
}

impl MimeRule {
    /// Build the rule from an allow-list, e.g. `MimeRule::new(["image/png", "image/jpeg"])`.
    pub fn new<I, S>(allowed: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            allowed: allowed
                .into_iter()
                .map(|s| s.into().trim().to_ascii_lowercase())
                .collect(),
        }
    }

    /// Check a file's declared content type against the allow-list.
    pub fn check(&self, content_type: Option<&str>) -> Result<(), String> {
        let ct = match content_type {
            Some(c) => c.trim().to_ascii_lowercase(),
            None => {
                return Err(format!(
                    "This field must be one of the allowed types: {}",
                    self.allowed.join(", ")
                ))
            }
        };
        let group = ct.split('/').next().unwrap_or("");
        let ok = self
            .allowed
            .iter()
            .any(|a| a == &ct || (!a.contains('/') && a == group));
        if ok {
            Ok(())
        } else {
            Err(format!(
                "This field must be one of the allowed types: {} (got `{}`)",
                self.allowed.join(", "),
                ct
            ))
        }
    }
}

/// Enforces minimum and/or maximum byte size on an upload.
///
/// Bounds are inclusive and expressed in bytes; use [`kb`]/[`mb`] for readable
/// limits (`FileSizeRule::new().max(mb(5))`).
#[derive(Default)]
pub struct FileSizeRule {
    min: Option<u64>,
    max: Option<u64>,
}

impl FileSizeRule {
    /// A size rule with no bounds yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the minimum size in bytes.
    pub fn min(mut self, bytes: u64) -> Self {
        self.min = Some(bytes);
        self
    }

    /// Set the maximum size in bytes.
    pub fn max(mut self, bytes: u64) -> Self {
        self.max = Some(bytes);
        self
    }

    /// Check a file's byte size against the configured bounds.
    pub fn check(&self, size: usize) -> Result<(), String> {
        let size = size as u64;
        if let Some(min) = self.min {
            if size < min {
                return Err(format!(
                    "This file is too small: {} (minimum {} bytes)",
                    human_size(size),
                    min
                ));
            }
        }
        if let Some(max) = self.max {
            if size > max {
                return Err(format!(
                    "This file is too large: {} (maximum {} bytes)",
                    human_size(size),
                    max
                ));
            }
        }
        Ok(())
    }
}

/// Format a byte count into a short human-readable string for error messages.
fn human_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.2} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.2} KB", bytes as f64 / 1024.0)
    } else {
        format!("{} bytes", bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kb_mb_helpers() {
        assert_eq!(kb(1), 1024);
        assert_eq!(kb(2), 2048);
        assert_eq!(mb(1), 1024 * 1024);
        assert_eq!(mb(5), 5 * 1024 * 1024);
    }

    #[test]
    fn image_rule_accepts_image_mimes() {
        let rule = ImageRule::new();
        assert!(rule.check(Some("image/png")).is_ok());
        assert!(rule.check(Some("IMAGE/JPEG")).is_ok());
        assert!(rule.check(Some(" image/gif ")).is_ok());
    }

    #[test]
    fn image_rule_rejects_non_images() {
        let rule = ImageRule::new();
        assert!(rule.check(Some("application/pdf")).is_err());
        assert!(rule.check(Some("text/plain")).is_err());
        assert!(rule.check(None).is_err());
    }

    #[test]
    fn mime_rule_matches_exact_and_group() {
        let exact = MimeRule::new(["image/png", "image/jpeg"]);
        assert!(exact.check(Some("image/png")).is_ok());
        assert!(exact.check(Some("image/jpeg")).is_ok());
        assert!(exact.check(Some("image/gif")).is_err());

        let group = MimeRule::new(["application"]);
        assert!(group.check(Some("application/pdf")).is_ok());
        assert!(group.check(Some("application/zip")).is_ok());
        assert!(group.check(Some("image/png")).is_err());
        assert!(group.check(None).is_err());
    }

    #[test]
    fn file_size_rule_enforces_bounds() {
        let rule = FileSizeRule::new().min(kb(1)).max(mb(5));
        assert!(rule.check(kb(1) as usize).is_ok());
        assert!(rule.check(mb(5) as usize).is_ok());
        assert!(rule.check(mb(1) as usize).is_ok());
        // Too small
        assert!(rule.check(512).is_err());
        // Too large
        assert!(rule.check((mb(5) + 1) as usize).is_err());
    }

    #[test]
    fn file_size_rule_open_bounds() {
        // Only a max.
        let max_only = FileSizeRule::new().max(mb(1));
        assert!(max_only.check(0).is_ok());
        assert!(max_only.check((mb(1) + 1) as usize).is_err());
        // Only a min.
        let min_only = FileSizeRule::new().min(kb(1));
        assert!(min_only.check(kb(1) as usize).is_ok());
        assert!(min_only.check(0).is_err());
        // No bounds: anything passes.
        assert!(FileSizeRule::new().check(999_999).is_ok());
    }
}

/// Upper bound on bytes passed to file format or image readers.
pub const MAX_CONTENT_INSPECTION_BYTES: usize = 8 * 1024 * 1024;

/// A selected multipart upload. The filename is client metadata and is only
/// used for extension rules. MIME checks classify the bytes.
#[derive(Clone, Copy, Debug)]
pub struct Upload<'a> {
    pub filename: &'a str,
    pub bytes: &'a [u8],
}

/// Byte-based limits for an upload.
#[derive(Clone, Copy, Debug)]
pub enum UploadSize {
    Exact(u64),
    Min(u64),
    Max(u64),
    Between { min: u64, max: u64 },
}

/// Typed checks for multipart uploads. These can be shared by a write handler
/// and the `precognitive_uploads` middleware.
#[derive(Clone, Debug)]
pub enum UploadRule {
    Required,
    File,
    Extensions(Vec<String>),
    MimeTypes(Vec<String>),
    Mimes(Vec<String>),
    Image {
        allow_svg: bool,
    },
    Encoding(super::TextEncodingRule),
    Size(UploadSize),
    #[cfg(feature = "image-content")]
    Dimensions(ImageDimensionsRule),
}

impl UploadRule {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Required => "required",
            Self::File => "file",
            Self::Extensions(_) => "extensions",
            Self::MimeTypes(_) => "mimetypes",
            Self::Mimes(_) => "mimes",
            Self::Image { .. } => "image",
            Self::Encoding(_) => "encoding",
            Self::Size(UploadSize::Exact(_)) => "size",
            Self::Size(UploadSize::Min(_)) => "min",
            Self::Size(UploadSize::Max(_)) => "max",
            Self::Size(UploadSize::Between { .. }) => "between",
            #[cfg(feature = "image-content")]
            Self::Dimensions(_) => "dimensions",
        }
    }

    /// Missing files are optional unless `Required` is configured.
    pub fn check(&self, upload: Option<Upload<'_>>) -> Result<(), String> {
        let failed = || format!("This upload failed the {} rule", self.name());
        let Some(upload) = upload else {
            return if matches!(self, Self::Required) {
                Err(failed())
            } else {
                Ok(())
            };
        };
        let allowed = match self {
            Self::Required | Self::File => valid_name(upload.filename),
            Self::Extensions(allowed) => {
                valid_name(upload.filename)
                    && upload
                        .filename
                        .rsplit_once('.')
                        .is_some_and(|(_, extension)| {
                            !extension.is_empty()
                                && allowed
                                    .iter()
                                    .any(|candidate| candidate.eq_ignore_ascii_case(extension))
                        })
            }
            Self::MimeTypes(allowed) => detect_format(upload).is_some_and(|format| {
                allowed
                    .iter()
                    .any(|candidate| matches_mime(candidate, format.media_type()))
            }),
            Self::Mimes(allowed) => detect_format(upload).is_some_and(|format| {
                allowed.iter().any(|extension| {
                    let extension = extension.to_ascii_lowercase();
                    extension == format.extension()
                        || mime_guess::from_ext(&extension)
                            .iter()
                            .any(|mime| mime.essence_str() == format.media_type())
                })
            }),
            Self::Image { allow_svg } => detect_format(upload).is_some_and(|format| {
                matches!(
                    format.media_type(),
                    "image/png"
                        | "image/jpeg"
                        | "image/gif"
                        | "image/bmp"
                        | "image/webp"
                        | "image/avif"
                        | "image/heic"
                        | "image/heif"
                        | "image/heic-sequence"
                        | "image/heif-sequence"
                ) || (*allow_svg && format.media_type() == "image/svg+xml")
            }),
            Self::Encoding(encoding) => {
                upload.bytes.len() <= MAX_CONTENT_INSPECTION_BYTES
                    && encoding.check_bytes(upload.bytes).is_ok()
            }
            Self::Size(bounds) => {
                let size = upload.bytes.len() as u64;
                match bounds {
                    UploadSize::Exact(expected) => size == *expected,
                    UploadSize::Min(min) => size >= *min,
                    UploadSize::Max(max) => size <= *max,
                    UploadSize::Between { min, max } => (*min..=*max).contains(&size),
                }
            }
            #[cfg(feature = "image-content")]
            Self::Dimensions(rule) => rule.matches(upload.bytes),
        };
        allowed.then_some(()).ok_or_else(failed)
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 255 && !name.contains(['\0', '/', '\\'])
}

fn detect_format(upload: Upload<'_>) -> Option<file_format::FileFormat> {
    (!upload.bytes.is_empty() && upload.bytes.len() <= MAX_CONTENT_INSPECTION_BYTES)
        .then(|| file_format::FileFormat::from_bytes(upload.bytes))
}

fn matches_mime(pattern: &str, actual: &str) -> bool {
    pattern.eq_ignore_ascii_case(actual)
        || pattern.strip_suffix("/*").is_some_and(|group| {
            actual
                .split_once('/')
                .is_some_and(|(major, _)| major.eq_ignore_ascii_case(group))
        })
}

/// Raster dimensions and exact aspect ratio checks read image metadata without
/// allocating a decoded raster. Enable the `image-content` feature.
#[cfg(feature = "image-content")]
#[derive(Clone, Copy, Debug, Default)]
pub struct ImageDimensionsRule {
    pub min_width: Option<u32>,
    pub max_width: Option<u32>,
    pub min_height: Option<u32>,
    pub max_height: Option<u32>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub ratio: Option<(u32, u32)>,
    pub min_ratio: Option<(u32, u32)>,
    pub max_ratio: Option<(u32, u32)>,
    /// Explicit permission for recognized SVG metadata, where fixed raster
    /// dimensions are not available.
    pub allow_svg: bool,
}

#[cfg(feature = "image-content")]
impl ImageDimensionsRule {
    fn matches(&self, bytes: &[u8]) -> bool {
        if bytes.len() > MAX_CONTENT_INSPECTION_BYTES {
            return false;
        }
        if self.allow_svg
            && file_format::FileFormat::from_bytes(bytes).media_type() == "image/svg+xml"
        {
            return true;
        }
        let raster = || {
            image::ImageReader::new(std::io::Cursor::new(bytes))
                .with_guessed_format()
                .ok()?
                .into_dimensions()
                .ok()
        };
        let iso_image = || {
            let format = file_format::FileFormat::from_bytes(bytes);
            matches!(
                format.media_type(),
                "image/avif"
                    | "image/heic"
                    | "image/heif"
                    | "image/heic-sequence"
                    | "image/heif-sequence"
            )
            .then(|| super::iso_image::primary_dimensions(bytes))
            .flatten()
        };
        let Some((width, height)) = raster().or_else(iso_image) else {
            return false;
        };
        width > 0
            && height > 0
            && self.min_width.is_none_or(|min| width >= min)
            && self.max_width.is_none_or(|max| width <= max)
            && self.min_height.is_none_or(|min| height >= min)
            && self.max_height.is_none_or(|max| height <= max)
            && self.width.is_none_or(|expected| width == expected)
            && self.height.is_none_or(|expected| height == expected)
            && self.ratio.is_none_or(|ratio| {
                ratio_delta(width, height, ratio)
                    .is_some_and(|(delta, tolerance)| delta.abs() <= tolerance)
            })
            && self.min_ratio.is_none_or(|ratio| {
                ratio_delta(width, height, ratio)
                    .is_some_and(|(delta, tolerance)| delta >= -tolerance)
            })
            && self.max_ratio.is_none_or(|ratio| {
                ratio_delta(width, height, ratio)
                    .is_some_and(|(delta, tolerance)| delta <= tolerance)
            })
    }
}

#[cfg(feature = "image-content")]
fn ratio_delta(
    width: u32,
    height: u32,
    (numerator, denominator): (u32, u32),
) -> Option<(f64, f64)> {
    if numerator == 0 || denominator == 0 || height == 0 {
        return None;
    }
    let width = f64::from(width);
    let height = f64::from(height);
    let ratio = f64::from(numerator) / f64::from(denominator);
    // Roundings of one pixel produce proportionally larger ratio changes in
    // small raster images. Use the same size-dependent tolerance as Laravel.
    let tolerance = ((width + height) / 2.0).max(height) + 1.0;
    Some((width / height - ratio, tolerance.recip()))
}
