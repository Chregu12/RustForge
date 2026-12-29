use axum::{
    body::{to_bytes, Body},
    extract::{DefaultBodyLimit, Multipart, Path as RoutePath, State},
    http::{header, Request, StatusCode},
    response::Response,
    routing::post,
    Json, Router,
};
use bytes::Bytes;
use rf_upload::{FileUpload, UploadConfig, UploadError, UploadedFile};
use std::{
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};
use tower::ServiceExt;

const BOUNDARY: &str = "rustforge-upload-fixture";

fn multipart_headers(filename: &str, mime: &str) -> String {
    format!(
        "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"comment\"\r\n\r\nlocal fixture\r\n\
         --{BOUNDARY}\r\nContent-Disposition: form-data; name=\"upload\"; filename=\"{filename}\"\r\n\
         Content-Type: {mime}\r\n\r\n"
    )
}

fn multipart_body(filename: &str, mime: &str, file: &[u8]) -> Body {
    let mut payload = multipart_headers(filename, mime).into_bytes();
    payload.extend_from_slice(file);
    payload.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
    Body::from(payload)
}

async fn request(router: &Router, route: &str, body: Body) -> Response {
    router
        .clone()
        .oneshot(
            Request::post(route)
                .header(
                    header::CONTENT_TYPE,
                    format!("multipart/form-data; boundary={BOUNDARY}"),
                )
                .body(body)
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn stored(response: Response) -> UploadedFile {
    assert_eq!(response.status(), StatusCode::OK);
    serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap()
}

async fn upload(
    State(config): State<UploadConfig>,
    RoutePath(name): RoutePath<String>,
    mut multipart: Multipart,
) -> Result<Json<UploadedFile>, UploadError> {
    let file = FileUpload::from_multipart_with_config(&mut multipart, &config).await?;
    Ok(Json(file.store_as(config.storage_dir, &name).await?))
}

fn raw_router(directory: &Path, max_size: Option<u64>, max_body: usize) -> Router {
    Router::new()
        .route("/upload/{name}", post(upload))
        .layer(DefaultBodyLimit::max(max_body))
        .with_state(UploadConfig {
            max_size,
            storage_dir: directory.to_owned(),
            ..UploadConfig::default()
        })
}

#[tokio::test]
async fn multipart_rejects_oversize_chunks_without_reading_the_rest() {
    let directory = tempfile::tempdir().unwrap();
    let router = raw_router(directory.path(), Some(8), 4096);
    let chunks_read = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&chunks_read);
    let segments = futures::stream::unfold(0, move |index| {
        let counter = Arc::clone(&counter);
        async move {
            if index > 101 {
                return None;
            }
            // Model separately arriving transport frames. Multipart may buffer
            // all frames that are immediately available, up to the route limit.
            tokio::task::yield_now().await;
            counter.fetch_add(1, Ordering::Relaxed);
            let bytes = match index {
                0 => Bytes::from(multipart_headers("source.txt", "text/plain")),
                101 => Bytes::from(format!("\r\n--{BOUNDARY}--\r\n")),
                _ => Bytes::from_static(b"abcdefgh"),
            };
            Some((Ok::<_, std::io::Error>(bytes), index + 1))
        }
    });
    let response = request(&router, "/upload/excess.txt", Body::from_stream(segments)).await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert!(chunks_read.load(Ordering::Relaxed) < 102);
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);

    let response = request(
        &router,
        "/upload/exact.txt",
        multipart_body("source.txt", "text/plain", b"abcdefgh"),
    )
    .await;
    let file = stored(response).await;
    assert_eq!(file.size, 8);
    assert_eq!(std::fs::read(file.path).unwrap(), b"abcdefgh");

    let router = raw_router(directory.path(), None, 256);
    let response = request(
        &router,
        "/upload/request-excess.txt",
        multipart_body("source.txt", "text/plain", &[b'a'; 256]),
    )
    .await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert!(!directory.path().join("request-excess.txt").exists());
}

#[tokio::test]
async fn concurrent_named_uploads_publish_only_one_complete_file() {
    let directory = tempfile::tempdir().unwrap();
    let router = raw_router(directory.path(), Some(1024), 4096);
    let (left, right) = tokio::join!(
        request(
            &router,
            "/upload/same.txt",
            multipart_body("left.txt", "text/plain", b"left")
        ),
        request(
            &router,
            "/upload/same.txt",
            multipart_body("right.txt", "text/plain", b"right")
        ),
    );
    let expected: &[u8] = match (left.status(), right.status()) {
        (StatusCode::OK, StatusCode::CONFLICT) => b"left",
        (StatusCode::CONFLICT, StatusCode::OK) => b"right",
        pair => panic!("expected one publish, got {pair:?}"),
    };
    assert_eq!(
        std::fs::read(directory.path().join("same.txt")).unwrap(),
        expected
    );
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn named_multipart_upload_does_not_follow_a_destination_symlink() {
    let directory = tempfile::tempdir().unwrap();
    let uploads = directory.path().join("uploads");
    std::fs::create_dir(&uploads).unwrap();
    let other_file = directory.path().join("untouched.txt");
    std::fs::write(&other_file, b"untouched").unwrap();
    std::os::unix::fs::symlink(&other_file, uploads.join("target.txt")).unwrap();
    let router = raw_router(&uploads, Some(1024), 4096);

    let response = request(
        &router,
        "/upload/target.txt",
        multipart_body("source.txt", "text/plain", b"new data"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(std::fs::read(&other_file).unwrap(), b"untouched");
    assert!(uploads.join("target.txt").is_symlink());
    assert_eq!(std::fs::read_dir(&uploads).unwrap().count(), 1);

    let response = request(
        &router,
        "/upload/..%2Foutside.txt",
        multipart_body("source.txt", "text/plain", b"allowed"),
    )
    .await;
    let file = stored(response).await;
    assert_eq!(file.path, uploads.join(".._outside.txt"));
    assert!(!directory.path().join("outside.txt").exists());
}

#[cfg(feature = "image-processing")]
mod images {
    use super::*;
    use image::{DynamicImage, Rgba, RgbaImage};
    use rf_upload::image_processing::{ImageFormat, ImageProcessor, ResizeMode};
    use std::io::Cursor;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let image = DynamicImage::ImageRgba8(RgbaImage::from_fn(width, height, |x, _| {
            if x < width / 2 {
                Rgba([245, 20, 20, 255])
            } else {
                Rgba([10, 30, 220, 80])
            }
        }));
        let mut bytes = Cursor::new(Vec::new());
        image.write_to(&mut bytes, ImageFormat::Png).unwrap();
        bytes.into_inner()
    }

    async fn transform(
        State(config): State<UploadConfig>,
        mut multipart: Multipart,
    ) -> Result<Json<UploadedFile>, UploadError> {
        let file = FileUpload::from_multipart_with_config(&mut multipart, &config).await?;
        let image = file
            .process_image(|image| {
                image
                    .try_crop(8, 0, 8, 8)?
                    .try_resize(4, 4, ResizeMode::Exact)
            })
            .await?;
        Ok(Json(
            image
                .store_as(config.storage_dir, "thumbnail.png", ImageFormat::Jpeg)
                .await?,
        ))
    }

    #[tokio::test]
    async fn multipart_image_is_cropped_resized_encoded_and_saved() {
        let directory = tempfile::tempdir().unwrap();
        let router = Router::new()
            .route("/image", post(transform))
            .layer(DefaultBodyLimit::max(4096))
            .with_state(UploadConfig {
                allowed_mime_types: vec!["image/png".to_owned()],
                max_size: Some(2048),
                storage_dir: directory.path().to_owned(),
            });

        let response = request(
            &router,
            "/image",
            multipart_body("sample.png", "image/png", b"fake"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);

        let png = png(16, 8);
        let response = request(
            &router,
            "/image",
            multipart_body("sample.png", "text/plain", &png),
        )
        .await;
        assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
        let response = request(
            &router,
            "/image",
            multipart_body("sample.png", "image/png", &png),
        )
        .await;
        let file = stored(response).await;
        assert_eq!(file.filename, "thumbnail.jpg");
        assert_eq!(file.extension(), Some("jpg"));
        assert_eq!(file.mime_type, "image/jpeg");
        let bytes = std::fs::read(&file.path).unwrap();
        assert_eq!(file.size, bytes.len() as u64);
        assert_eq!(image::guess_format(&bytes).unwrap(), ImageFormat::Jpeg);
        let image = image::open(file.path).unwrap().into_rgb8();
        assert_eq!(image.dimensions(), (4, 4));
        for pixel in image.pixels() {
            assert!(
                pixel[0] < 30 && pixel[1] < 60 && pixel[2] > 185,
                "{pixel:?}"
            );
        }
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn image_dimensions_transforms_and_save_format_are_checked() {
        let bytes = png(16, 8);
        for (mode, dimensions) in [
            (ResizeMode::Fit, (6, 3)),
            (ResizeMode::Fill, (6, 6)),
            (ResizeMode::Exact, (6, 6)),
        ] {
            let image = ImageProcessor::from_bytes(&bytes).unwrap();
            assert_eq!(image.dimensions().unwrap(), (16, 8));
            let image = image.try_resize(6, 6, mode).unwrap();
            assert_eq!(image.dimensions().unwrap(), dimensions);
        }
        let stripes = DynamicImage::ImageRgba8(RgbaImage::from_fn(12, 4, |x, _| {
            if (4..8).contains(&x) {
                Rgba([0, 255, 0, 255])
            } else {
                Rgba([255, 0, 0, 255])
            }
        }));
        let mut stripe_bytes = Cursor::new(Vec::new());
        stripes
            .write_to(&mut stripe_bytes, ImageFormat::Png)
            .unwrap();
        let filled = ImageProcessor::from_bytes(&stripe_bytes.into_inner())
            .unwrap()
            .try_resize(4, 4, ResizeMode::Fill)
            .unwrap()
            .to_bytes(ImageFormat::Png)
            .unwrap();
        assert!(image::load_from_memory(&filled)
            .unwrap()
            .into_rgba8()
            .pixels()
            .all(|pixel| *pixel == Rgba([0, 255, 0, 255])));

        let portrait = ImageProcessor::from_bytes(&png(1024, 1))
            .unwrap()
            .try_resize(1, 1024, ResizeMode::Fill)
            .unwrap();
        assert_eq!(portrait.dimensions().unwrap(), (1, 1024));

        let from_bytes = || ImageProcessor::from_bytes(&bytes).unwrap();
        assert!(from_bytes().try_resize(0, 8, ResizeMode::Fit).is_err());
        assert!(from_bytes()
            .try_resize(u32::MAX, u32::MAX, ResizeMode::Fill)
            .is_err());
        assert!(from_bytes().try_crop(15, 7, 2, 2).is_err());
        assert!(from_bytes()
            .crop(u32::MAX, 0, 2, 2)
            .to_bytes(ImageFormat::Png)
            .is_err());
        assert!(from_bytes().try_crop(7, 7, 0, 1).is_err());
        assert!(ImageProcessor::from_bytes(&png(8193, 1)).is_err());

        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("output.jpg");
        std::fs::write(&destination, b"prior bytes").unwrap();
        assert!(from_bytes()
            .resize(0, 8, ResizeMode::Exact)
            .save(&destination)
            .is_err());
        assert_eq!(std::fs::read(&destination).unwrap(), b"prior bytes");
        from_bytes().save(&destination).unwrap();
        let encoded = std::fs::read(&destination).unwrap();
        assert_eq!(image::guess_format(&encoded).unwrap(), ImageFormat::Jpeg);
        assert_eq!(
            ImageProcessor::from_path(&destination)
                .unwrap()
                .dimensions()
                .unwrap(),
            (16, 8)
        );
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }
}
