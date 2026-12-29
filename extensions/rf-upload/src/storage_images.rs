//! Read images from configured disks and publish transformed image objects.

use crate::image_processing::{ImageFormat, ImageProcessor};
use crate::{blocking, UploadError, UploadResult};
use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
};
use rf_storage::{Storage, StorageError};

/// Format and encoded size of the stored image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoredImage {
    pub format: ImageFormat,
    pub width: u32,
    pub height: u32,
    pub size: usize,
}

#[derive(Debug, thiserror::Error)]
pub enum ImageStorageError {
    #[error("Could not read the source image")]
    Read(#[source] StorageError),
    #[error("Could not process the image")]
    Process(#[from] UploadError),
    #[error("Could not store the transformed image")]
    Write(#[source] StorageError),
}

impl IntoResponse for ImageStorageError {
    fn into_response(self) -> Response {
        let status = match self {
            Self::Read(StorageError::ReadLimit { .. })
            | Self::Process(UploadError::FileTooLarge(..)) => StatusCode::PAYLOAD_TOO_LARGE,
            Self::Read(StorageError::InvalidPath(_))
            | Self::Write(StorageError::InvalidPath(_)) => StatusCode::BAD_REQUEST,
            Self::Read(StorageError::FileNotFound(_)) => StatusCode::NOT_FOUND,
            Self::Process(UploadError::ImageProcessing(_)) => StatusCode::UNPROCESSABLE_ENTITY,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        (
            status,
            status.canonical_reason().unwrap_or("Image request failed"),
        )
            .into_response()
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ImageTransferLimits {
    pub input_bytes: usize,
    pub output_bytes: usize,
}

/// An object on a previously configured storage disk.
pub struct ImageObject<'a> {
    pub disk: &'a dyn Storage,
    pub key: &'a str,
}

impl<'a> ImageObject<'a> {
    pub fn new(disk: &'a dyn Storage, key: &'a str) -> Self {
        Self { disk, key }
    }
}

/// Transform an image and write it to a storage object. Source and destination
/// can refer to different disks or to the same object. The write starts only
/// after decoding, transforming, and encoding succeed. If the destination
/// already exists, the disk's usual overwrite semantics apply.
///
/// The encoded source is limited by `input_limit`. The decoder and resize
/// limits from [ImageProcessor] also apply. Transforming runs on the blocking
/// pool. Dropping this future before publication does not start a write.
pub async fn transform_image(
    source: ImageObject<'_>,
    destination: ImageObject<'_>,
    input_limit: usize,
    format: ImageFormat,
    transform: impl FnOnce(ImageProcessor) -> UploadResult<ImageProcessor> + Send + 'static,
) -> Result<StoredImage, ImageStorageError> {
    transform_image_bounded(
        source,
        destination,
        ImageTransferLimits {
            input_bytes: input_limit,
            output_bytes: 64 * 1024 * 1024,
        },
        format,
        transform,
    )
    .await
}

/// Transform configured disk objects with explicit encoded input and output budgets.
pub async fn transform_image_bounded(
    source: ImageObject<'_>,
    destination: ImageObject<'_>,
    limits: ImageTransferLimits,
    format: ImageFormat,
    transform: impl FnOnce(ImageProcessor) -> UploadResult<ImageProcessor> + Send + 'static,
) -> Result<StoredImage, ImageStorageError> {
    let input = source
        .disk
        .get_bounded(source.key, limits.input_bytes)
        .await
        .map_err(ImageStorageError::Read)?;

    let (contents, result) = blocking(move || {
        let processor = transform(ImageProcessor::from_bytes(&input)?)?;
        let (width, height) = processor.dimensions()?;
        let contents = processor.to_bytes_bounded(format, limits.output_bytes)?;
        let result = StoredImage {
            width,
            height,
            format,
            size: contents.len(),
        };
        Ok((contents, result))
    })
    .await?;

    destination
        .disk
        .put_with_content_type(destination.key, contents, format.to_mime_type())
        .await
        .map_err(ImageStorageError::Write)?;

    Ok(result)
}
