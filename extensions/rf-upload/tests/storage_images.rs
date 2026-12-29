#![cfg(feature = "storage-images")]

use image::{DynamicImage, Rgba, RgbaImage};
use rf_storage::{LocalStorage, MemoryStorage, Storage, StorageError};
use rf_upload::{
    image_processing::{ImageFormat, ImageProcessor, ResizeMode},
    storage_images::{transform_image, ImageObject, ImageStorageError},
};
use std::io::Cursor;

fn source_image() -> Vec<u8> {
    let image = RgbaImage::from_fn(8, 4, |x, y| Rgba([10 * x as u8, 30 * y as u8, 150, 255]));
    let mut bytes = Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(image)
        .write_to(&mut bytes, ImageFormat::Png)
        .unwrap();
    bytes.into_inner()
}

async fn transform_from(source: &dyn Storage, destination: &dyn Storage) {
    let input = source_image();
    let input_len = input.len();
    source
        .put("photos/source.png", input.clone())
        .await
        .unwrap();
    let stored = transform_image(
        ImageObject::new(source, "photos/source.png"),
        ImageObject::new(destination, "photos/result.jpg"),
        input_len,
        ImageFormat::Jpeg,
        |image| {
            image
                .try_crop(2, 0, 4, 4)?
                .try_resize(2, 2, ResizeMode::Exact)
        },
    )
    .await
    .unwrap();

    let result = destination.get("photos/result.jpg").await.unwrap();
    assert_eq!(stored.size, result.len());
    assert_eq!((stored.width, stored.height), (2, 2));
    assert_eq!(image::guess_format(&result).unwrap(), ImageFormat::Jpeg);
    assert_eq!(
        ImageProcessor::from_bytes(&result)
            .unwrap()
            .dimensions()
            .unwrap(),
        (2, 2)
    );
    assert_eq!(source.get("photos/source.png").await.unwrap(), input);

    let error = transform_image(
        ImageObject::new(source, "photos/source.png"),
        ImageObject::new(destination, "photos/result.jpg"),
        input_len - 1,
        ImageFormat::Png,
        |_| panic!("oversized images must be rejected before transformation"),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        ImageStorageError::Read(StorageError::ReadLimit { limit }) if limit == input_len - 1
    ));
    assert_eq!(destination.get("photos/result.jpg").await.unwrap(), result);

    let error = transform_image(
        ImageObject::new(source, "photos/source.png"),
        ImageObject::new(destination, "photos/result.jpg"),
        input_len,
        ImageFormat::Png,
        |image| image.try_crop(12, 0, 4, 4),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, ImageStorageError::Process(_)));
    assert_eq!(destination.get("photos/result.jpg").await.unwrap(), result);
    source.delete("photos/source.png").await.unwrap();
    destination.delete("photos/result.jpg").await.unwrap();
}

#[tokio::test]
async fn transforms_from_a_disk_into_a_different_disk() {
    let root = tempfile::tempdir().unwrap();
    let source = LocalStorage::new(root.path(), "http://localhost")
        .await
        .unwrap();
    let destination = MemoryStorage::new();
    transform_from(&source, &destination).await;
}

#[cfg(feature = "s3-images")]
#[tokio::test]
#[ignore = "requires an isolated loopback S3 endpoint; see rf-upload README"]
async fn transforms_an_s3_object_and_publishes_the_result_back_to_s3() {
    use rf_storage::{S3Config, S3Storage};
    let address: std::net::SocketAddr = std::env::var("RF_S3_TEST_ADDR")
        .expect("set RF_S3_TEST_ADDR for a loopback S3 test endpoint")
        .parse()
        .expect("specify the loopback address and port");
    assert!(address.ip().is_loopback());

    let ca = std::env::var_os("RF_S3_TEST_CA_PEM");
    let scheme = if ca.is_some() { "https" } else { "http" };
    let config = S3Config {
        bucket: "test-bucket".to_owned(),
        region: "us-east-1".to_owned(),
        endpoint: Some(format!("{scheme}://{address}")),
        access_key: std::env::var("RF_S3_TEST_ACCESS_KEY")
            .unwrap_or_else(|_| "rf-upload-test".into()),
        secret_key: std::env::var("RF_S3_TEST_PASSWORD")
            .unwrap_or_else(|_| "rf-upload-test-secret".into()),
        path_style: true,
    };
    let storage = if let Some(ca) = ca {
        S3Storage::with_private_roots(config, &std::fs::read(ca).unwrap())
            .await
            .unwrap()
    } else {
        S3Storage::new(config).await.unwrap()
    };
    transform_from(&storage, &storage).await;
}

#[tokio::test]
async fn transform_http_route_rejects_output_over_budget_without_overwriting() {
    use axum::{
        body::Body,
        extract::Path,
        http::{Request, StatusCode},
        routing::post,
        Router,
    };
    use rf_upload::storage_images::{transform_image_bounded, ImageTransferLimits};
    use std::sync::Arc;
    use tower::ServiceExt;

    let disk = Arc::new(MemoryStorage::new());
    disk.put("source.png", source_image()).await.unwrap();
    disk.put("existing.png", b"previous object".to_vec())
        .await
        .unwrap();
    let app = Router::new().route(
        "/images/{limit}",
        post({
            let disk = disk.clone();
            move |Path(limit): Path<usize>| {
                let disk = disk.clone();
                async move {
                    transform_image_bounded(
                        ImageObject::new(disk.as_ref(), "source.png"),
                        ImageObject::new(disk.as_ref(), "existing.png"),
                        ImageTransferLimits {
                            input_bytes: 4096,
                            output_bytes: limit,
                        },
                        ImageFormat::Png,
                        |image| image.try_resize(2, 2, ResizeMode::Exact),
                    )
                    .await
                    .map(|_| StatusCode::CREATED)
                }
            }
        }),
    );
    for (limit, status) in [
        (12, StatusCode::PAYLOAD_TOO_LARGE),
        (1024, StatusCode::CREATED),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::post(format!("/images/{limit}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), status);
        if limit == 12 {
            assert_eq!(disk.get("existing.png").await.unwrap(), b"previous object");
        }
    }
    assert_eq!(
        ImageProcessor::from_bytes(&disk.get("existing.png").await.unwrap())
            .unwrap()
            .dimensions()
            .unwrap(),
        (2, 2)
    );
}
