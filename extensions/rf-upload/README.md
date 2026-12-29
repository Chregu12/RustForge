# rf-upload

Read bounded multipart files, validate their metadata, and save them to an
application-owned local directory. Enable `image-processing` to decode,
resize, crop, and re-encode images.

## Multipart image upload

This Axum handler reads the first file, decodes it in a blocking task, and
stores a center-cropped JPEG thumbnail. Non-file form fields can precede the
upload.

```rust
use axum::{extract::{DefaultBodyLimit, Multipart}, routing::post, Json, Router};
use rf_upload::{
    image_processing::{ImageFormat, ResizeMode},
    FileUpload, UploadConfig, UploadError, UploadedFile,
};

async fn upload_thumbnail(mut multipart: Multipart) -> Result<Json<UploadedFile>, UploadError> {
    let config = UploadConfig {
        allowed_mime_types: vec!["image/".to_owned()],
        max_size: Some(2 * 1024 * 1024),
        storage_dir: "uploads/thumbnails".into(),
    };
    let upload = FileUpload::from_multipart_with_config(&mut multipart, &config).await?;
    let image = upload.process_image(|image| image.try_resize(256, 256, ResizeMode::Fill)).await?;
    let stored = image.store_as(&config.storage_dir, "avatar", ImageFormat::Jpeg).await?;
    Ok(Json(stored))
}

fn router() -> Router {
    Router::new()
        .route("/avatar", post(upload_thumbnail))
        .layer(DefaultBodyLimit::max(2 * 1024 * 1024 + 64 * 1024))
}
```

Set Axum's body limit to bound the multipart stream and leave room for form
headers and boundaries. `max_size` caps the file itself while reading its
chunks. The original `from_multipart` uses a 10 MiB per-file cap and honors
the route's body limit. Oversize uploads return HTTP 413.

MIME validation checks the type declared by the client. Image processing
decodes the actual bytes and rejects malformed images. The output format
determines the filename extension, MIME type, and bytes on disk. JPEG output
converts to 8-bit RGB and discards transparency.

## Transformations

- `Fit` preserves the aspect ratio within the requested bounds.
- `Fill` center-crops to the requested aspect ratio, then resizes.
- `Exact` produces the requested dimensions.
- `try_crop(x, y, width, height)` requires a nonempty rectangle wholly inside
  the image. Use `dimensions()` to read dimensions before or after a transform.

The compatible `resize` and `crop` chains report invalid operations through
the next fallible operation. Use `try_resize` and `try_crop` for immediate
errors. Decoding and transformations limit dimensions to 8,192 pixels per side
and 16,777,216 pixels in total. Resize operations also bound their
intermediate pixel buffer.

## Local storage and migration

`FileUpload::store` generates a random name, and both file and image
`store_as` sanitize the supplied name to one filename component. These
methods publish the completed file without replacing an existing destination.
Use a unique name for a new version of a stored image, or handle HTTP 409 when
a name is already in use. Use an application-owned directory for uploads.

`ImageProcessor::save` selects the encoder from the trusted path's extension.
It writes to a temporary file before replacing the specified path, preserving
the previous file when encoding fails.

Run the multipart and local storage tests with:

```bash
cargo test -p rf-upload --features image-processing --test multipart_disk
```

## Images on storage disks

Enable `storage-images` and pass source and destination `ImageObject` handles
to `storage_images::transform_image`. Use the same objects your application
gets from `StorageManager::disk`. This supports local and in-memory disks and,
with `s3-images`, S3-compatible disks. Source bytes are bounded before decode.
The same decoder and pixel limits apply to images loaded from any disk. The
destination receives the encoded bytes and, on S3, the selected format's media
type. It follows the disk's normal overwrite rules.

For the live S3 check, use a new empty directory with a `test-bucket`
subdirectory. Start an S3-compatible local server and run the test against
its loopback address.

```sh
rclone serve s3 :local:/path/to/empty/directory --addr 127.0.0.1:19000 \
  --auth-key rf-upload-test,rf-upload-test-secret
RF_S3_TEST_ADDR=127.0.0.1:19000 cargo test --locked -p rf-upload \
  --features s3-images --test storage_images -- --ignored --exact \
  transforms_an_s3_object_and_publishes_the_result_back_to_s3
```

For HTTP handlers, use `transform_image_bounded` with input and output byte
budgets and a previously configured source and destination disk. Image
dimensions and decoder allocation are also bounded. Errors produce sanitized
Axum responses and failed transformations leave existing destination objects
intact. Transformations retrieve remote objects through the configured S3
client. There is no URL-fetching entry point for arbitrary request input.

Run the real S3 image fixture together with object CRUD using
`python3 scripts/test-service-transports.py --suite s3` and local Rclone.
