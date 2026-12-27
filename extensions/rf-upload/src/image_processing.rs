use crate::{
    blocking, safe_filename, store_file, FileUpload, UploadError, UploadResult, UploadedFile,
};
use image::{imageops::FilterType, DynamicImage, ImageDecoder, ImageError, ImageReader, Limits};
use std::{
    io::{self, BufRead, Cursor, Seek, SeekFrom, Write},
    path::Path,
};

pub use image::ImageFormat;

const MAX_SIDE: u32 = 8192;
const MAX_PIXELS: u64 = 16 * 1024 * 1024;
const MAX_DECODER_ALLOCATION: u64 = 256 * 1024 * 1024;

/// Image resize mode.
#[derive(Debug, Clone, Copy)]
pub enum ResizeMode {
    /// Fit inside the given dimensions while preserving the aspect ratio.
    Fit,
    /// Center-crop to fill the given dimensions while preserving the aspect ratio.
    Fill,
    /// Resize to the given dimensions, which may distort the image.
    Exact,
}

/// A decoded image with bounded dimensions and fallible transformations.
pub struct ImageProcessor {
    image: Result<DynamicImage, String>,
}

impl FileUpload {
    /// Decode and transform the upload on Tokio's blocking pool. The decoder
    /// recognizes the image from its content.
    pub async fn process_image(
        self,
        transform: impl FnOnce(ImageProcessor) -> UploadResult<ImageProcessor> + Send + 'static,
    ) -> UploadResult<ImageProcessor> {
        blocking(move || transform(ImageProcessor::from_bytes(self.as_bytes())?)).await
    }
}

impl ImageProcessor {
    /// Open and decode a local image. Recognizable content takes precedence over the extension.
    pub fn from_path<P: AsRef<Path>>(path: P) -> UploadResult<Self> {
        Self::decode(ImageReader::open(path)?.with_guessed_format()?)
    }

    /// Decode an image from its encoded bytes.
    pub fn from_bytes(bytes: &[u8]) -> UploadResult<Self> {
        Self::decode(ImageReader::new(Cursor::new(bytes)).with_guessed_format()?)
    }

    fn decode<R: BufRead + Seek>(mut reader: ImageReader<R>) -> UploadResult<Self> {
        let mut limits = Limits::default();
        limits.max_image_width = Some(MAX_SIDE);
        limits.max_image_height = Some(MAX_SIDE);
        limits.max_alloc = Some(MAX_DECODER_ALLOCATION);
        reader.limits(limits.clone());
        let mut decoder = reader.into_decoder().map_err(decode_error)?;
        let (width, height) = decoder.dimensions();
        check_size(width, height).map_err(UploadError::ImageProcessing)?;
        limits
            .reserve(decoder.total_bytes())
            .map_err(decode_error)?;
        decoder.set_limits(limits).map_err(decode_error)?;
        Ok(Self {
            image: Ok(DynamicImage::from_decoder(decoder).map_err(decode_error)?),
        })
    }

    /// Return the image's current dimensions, or any prior transformation error.
    pub fn dimensions(&self) -> UploadResult<(u32, u32)> {
        self.image
            .as_ref()
            .map(|image| (image.width(), image.height()))
            .map_err(|error| UploadError::ImageProcessing(error.clone()))
    }

    /// Resize the image. An invalid size is returned by the next fallible operation.
    pub fn resize(self, width: u32, height: u32, mode: ResizeMode) -> Self {
        Self {
            image: self
                .image
                .and_then(|image| resize(image, width, height, mode)),
        }
    }

    /// Resize the image and report invalid dimensions immediately.
    pub fn try_resize(self, width: u32, height: u32, mode: ResizeMode) -> UploadResult<Self> {
        self.resize(width, height, mode).checked()
    }

    /// Crop to a rectangle. An invalid rectangle is returned by the next fallible operation.
    pub fn crop(self, x: u32, y: u32, width: u32, height: u32) -> Self {
        Self {
            image: self.image.and_then(|image| {
                check_size(width, height)?;
                if x.checked_add(width)
                    .is_none_or(|right| right > image.width())
                    || y.checked_add(height)
                        .is_none_or(|bottom| bottom > image.height())
                {
                    return Err("Crop rectangle is outside the image".to_owned());
                }
                Ok(image.crop_imm(x, y, width, height))
            }),
        }
    }

    /// Crop to a rectangle and report invalid coordinates immediately.
    pub fn try_crop(self, x: u32, y: u32, width: u32, height: u32) -> UploadResult<Self> {
        self.crop(x, y, width, height).checked()
    }

    fn checked(self) -> UploadResult<Self> {
        Ok(Self {
            image: Ok(self.image.map_err(UploadError::ImageProcessing)?),
        })
    }

    /// Save at a trusted local path using the format selected by its extension.
    /// Write the entire image before replacing an existing path.
    pub fn save<P: AsRef<Path>>(self, path: P) -> UploadResult<()> {
        let path = path.as_ref();
        let format = ImageFormat::from_path(path).map_err(decode_error)?;
        let directory = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
        self.encode(temporary.as_file_mut(), format)?;
        temporary.persist(path).map_err(|error| error.error)?;
        Ok(())
    }

    /// Encode and publish under a sanitized filename in the given directory.
    /// The selected format determines the stored extension and MIME type.
    /// An existing destination is a conflict.
    pub async fn store_as<P: AsRef<Path>>(
        self,
        directory: P,
        filename: &str,
        format: ImageFormat,
    ) -> UploadResult<UploadedFile> {
        let directory = directory.as_ref().to_owned();
        let name = safe_filename(filename)?;
        let extension = format.extensions_str().first().ok_or_else(|| {
            UploadError::ImageProcessing("The image format has no file extension".to_owned())
        })?;
        let filename = Path::new(&name)
            .with_extension(extension)
            .into_os_string()
            .into_string()
            .map_err(|_| UploadError::InvalidFilename)?;
        let filename = safe_filename(&filename)?;
        blocking(move || {
            store_file(
                &directory,
                filename,
                false,
                format.to_mime_type().to_owned(),
                |file| self.encode(file, format),
            )
        })
        .await
    }

    /// Encode to bytes in the specified format.
    pub fn to_bytes(self, format: ImageFormat) -> UploadResult<Vec<u8>> {
        let mut bytes = Cursor::new(Vec::new());
        self.encode(&mut bytes, format)?;
        Ok(bytes.into_inner())
    }

    /// Encode an image without growing the output buffer beyond `limit` bytes.
    pub fn to_bytes_bounded(self, format: ImageFormat, limit: usize) -> UploadResult<Vec<u8>> {
        let mut output = BoundedOutput {
            cursor: Cursor::new(Vec::new()),
            limit,
            exceeded: false,
        };
        let result = self.encode(&mut output, format);
        if output.exceeded {
            return Err(UploadError::FileTooLarge(
                (limit as u64).saturating_add(1),
                limit as u64,
            ));
        }
        result?;
        Ok(output.cursor.into_inner())
    }

    fn encode(self, writer: &mut (impl Write + Seek), format: ImageFormat) -> UploadResult<()> {
        let image = self.image.map_err(UploadError::ImageProcessing)?;
        // JPEG requires 8-bit luminance or RGB and cannot store alpha.
        let image = if format == ImageFormat::Jpeg {
            DynamicImage::ImageRgb8(image.into_rgb8())
        } else {
            image
        };
        image.write_to(writer, format).map_err(|error| match error {
            ImageError::IoError(error) => UploadError::Io(error),
            _ => decode_error(error),
        })
    }
}

fn decode_error(error: ImageError) -> UploadError {
    UploadError::ImageProcessing(error.to_string())
}

fn check_size(width: u32, height: u32) -> Result<(), String> {
    if width == 0
        || height == 0
        || width > MAX_SIDE
        || height > MAX_SIDE
        || u64::from(width) * u64::from(height) > MAX_PIXELS
    {
        return Err(format!("Unsupported image dimensions {width} × {height}"));
    }
    Ok(())
}

fn resize(
    mut image: DynamicImage,
    width: u32,
    height: u32,
    mode: ResizeMode,
) -> Result<DynamicImage, String> {
    check_size(width, height)?;
    let (source_width, source_height) = (image.width(), image.height());
    let source_is_wider =
        u64::from(source_width) * u64::from(height) > u64::from(source_height) * u64::from(width);

    let (width, height) = match mode {
        ResizeMode::Fit if source_is_wider => {
            (width, scaled_dimension(source_height, width, source_width))
        }
        ResizeMode::Fit => (
            scaled_dimension(source_width, height, source_height),
            height,
        ),
        ResizeMode::Fill => {
            let (crop_width, crop_height) = if source_is_wider {
                (
                    scaled_dimension(source_height, width, height),
                    source_height,
                )
            } else {
                (source_width, scaled_dimension(source_width, height, width))
            };
            image = image.crop_imm(
                (source_width - crop_width) / 2,
                (source_height - crop_height) / 2,
                crop_width,
                crop_height,
            );
            (width, height)
        }
        ResizeMode::Exact => (width, height),
    };
    if (image.width(), image.height()) == (width, height) {
        return Ok(image);
    }
    // image's separable filter first creates an RGBA32F intermediate at this size.
    if u64::from(image.width()) * u64::from(height) > MAX_PIXELS {
        return Err("Resize intermediate exceeds the image pixel limit".to_owned());
    }
    Ok(image.resize_exact(width, height, FilterType::Lanczos3))
}

// The ratio calculations use validated dimensions; callers select the fitting
// edge so the rounded result is within the corresponding image bound.
fn scaled_dimension(source: u32, numerator: u32, denominator: u32) -> u32 {
    let denominator = u64::from(denominator);
    ((u64::from(source) * u64::from(numerator) + denominator / 2) / denominator).max(1) as u32
}

struct BoundedOutput {
    cursor: Cursor<Vec<u8>>,
    limit: usize,
    exceeded: bool,
}

impl Write for BoundedOutput {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let end = self.cursor.position().saturating_add(bytes.len() as u64);
        if end > self.limit as u64 {
            self.exceeded = true;
            return Err(io::Error::other("image output limit exceeded"));
        }
        let output = self.cursor.get_mut();
        output
            .try_reserve_exact((end as usize).saturating_sub(output.len()))
            .map_err(io::Error::other)?;
        self.cursor.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.cursor.flush()
    }
}

impl Seek for BoundedOutput {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.cursor.seek(position)
    }
}
