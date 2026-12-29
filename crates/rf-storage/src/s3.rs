#![allow(dead_code)] // fields/methods retained for planned functionality, not read internally yet
//! S3-compatible storage backend

use crate::{Storage, StorageError, StorageResult};
use async_trait::async_trait;
use aws_config::BehaviorVersion;
use aws_sdk_s3::{
    config::{Credentials, Region},
    operation::get_object::GetObjectOutput,
    primitives::ByteStream,
    Client,
};
use aws_smithy_types::timeout::TimeoutConfig;
use jiff::Timestamp;
use std::time::Duration;

/// S3 storage configuration
#[derive(Clone)]
pub struct S3Config {
    pub bucket: String,
    pub region: String,
    pub endpoint: Option<String>, // For MinIO or other S3-compatible services
    pub access_key: String,
    pub secret_key: String,
    pub path_style: bool, // Force path-style URLs (for MinIO)
}

/// S3-compatible storage backend
pub struct S3Storage {
    config: S3Config,
    client: Client,
    base_url: String,
}

fn read_failure<E, R>(error: aws_sdk_s3::error::SdkError<E, R>) -> StorageError
where
    E: std::error::Error + 'static,
    R: std::fmt::Debug,
{
    use aws_sdk_s3::error::SdkError;
    use std::io::{Error, ErrorKind};

    if matches!(&error, SdkError::TimeoutError(_))
        || matches!(&error, SdkError::DispatchFailure(failure) if failure.is_timeout())
    {
        return Error::new(ErrorKind::TimedOut, "S3 read timed out").into();
    }
    if matches!(&error, SdkError::DispatchFailure(_)) {
        let mut cause = std::error::Error::source(&error);
        while let Some(source) = cause {
            if let Some(io) = source.downcast_ref::<Error>() {
                if matches!(
                    io.kind(),
                    ErrorKind::ConnectionRefused
                        | ErrorKind::ConnectionReset
                        | ErrorKind::ConnectionAborted
                        | ErrorKind::NotConnected
                        | ErrorKind::BrokenPipe
                ) {
                    return Error::new(io.kind(), "S3 connection unavailable").into();
                }
            }
            cause = source.source();
        }
    }
    StorageError::Other(error.to_string())
}

impl S3Storage {
    /// Create new S3 storage
    pub async fn new(config: S3Config) -> StorageResult<Self> {
        Self::build(config, rf_tls::webpki_roots())
    }

    /// Connect to a private S3-compatible service using verified pure ML-KEM.
    pub async fn with_private_roots(config: S3Config, pem: &[u8]) -> StorageResult<Self> {
        let roots = rf_tls::roots_from_pem(pem)
            .map_err(|_| StorageError::Other("Invalid S3 private trust roots".into()))?;
        Self::build(config, roots)
    }

    fn build(config: S3Config, roots: rf_tls::rustls::RootCertStore) -> StorageResult<Self> {
        if [
            &config.bucket,
            &config.region,
            &config.access_key,
            &config.secret_key,
        ]
        .iter()
        .any(|field| field.trim().is_empty())
        {
            return Err(StorageError::Other("Incomplete S3 configuration".into()));
        }
        if let Some(endpoint) = config.endpoint.as_deref() {
            let uri = endpoint
                .parse::<axum::http::Uri>()
                .map_err(|_| StorageError::Other("Invalid S3 endpoint".into()))?;
            if endpoint.contains(['@', '?', '#']) || uri.port_u16() == Some(0) {
                return Err(StorageError::Other("Invalid S3 endpoint".into()));
            }
        }
        let transport = rf_tls::aws::http_client_for_endpoint(config.endpoint.as_deref(), roots)
            .map_err(|_| StorageError::Other("Could not configure pure ML-KEM for S3".into()))?;
        let base_url = if let Some(endpoint) = &config.endpoint {
            format!("{}/{}", endpoint.trim_end_matches('/'), config.bucket)
        } else {
            format!(
                "https://s3.{}.amazonaws.com/{}",
                config.region, config.bucket
            )
        };

        let credentials = Credentials::new(
            &config.access_key,
            &config.secret_key,
            None,
            None,
            "rf-storage",
        );

        let region = Region::new(config.region.clone());

        let timeouts = TimeoutConfig::builder()
            .connect_timeout(Duration::from_secs(3))
            .read_timeout(Duration::from_secs(10))
            .operation_attempt_timeout(Duration::from_secs(20))
            .operation_timeout(Duration::from_secs(45))
            .build();
        let mut sdk_config_builder = aws_sdk_s3::Config::builder()
            .http_client(transport)
            .timeout_config(timeouts)
            .credentials_provider(credentials)
            .region(region)
            .force_path_style(config.path_style)
            .behavior_version(BehaviorVersion::latest());

        if let Some(endpoint) = &config.endpoint {
            sdk_config_builder = sdk_config_builder.endpoint_url(endpoint.trim_end_matches('/'));
        }

        let client = Client::from_conf(sdk_config_builder.build());

        Ok(Self {
            config,
            client,
            base_url,
        })
    }

    /// Check the configured S3 bucket using the same verified client as object operations.
    pub async fn check_bucket(&self) -> StorageResult<()> {
        self.client
            .head_bucket()
            .bucket(&self.config.bucket)
            .send()
            .await
            .map_err(|_| StorageError::Other("S3 bucket check failed".into()))?;
        Ok(())
    }

    /// Generate a signed URL for temporary access.
    pub async fn signed_url(&self, path: &str, expires_in: Duration) -> StorageResult<String> {
        let presigning_config = aws_sdk_s3::presigning::PresigningConfig::expires_in(expires_in)
            .map_err(|e| StorageError::Other(e.to_string()))?;

        let presigned_request = self
            .client
            .get_object()
            .bucket(&self.config.bucket)
            .key(path)
            .presigned(presigning_config)
            .await
            .map_err(|e| StorageError::Other(e.to_string()))?;

        Ok(presigned_request.uri().to_string())
    }

    async fn put_object(
        &self,
        path: &str,
        contents: Vec<u8>,
        content_type: Option<&str>,
    ) -> StorageResult<()> {
        self.client
            .put_object()
            .bucket(&self.config.bucket)
            .key(path)
            .body(ByteStream::from(contents))
            .set_content_type(content_type.map(str::to_owned))
            .send()
            .await
            .map_err(|error| StorageError::Other(error.to_string()))?;
        Ok(())
    }

    async fn get_object(&self, path: &str) -> StorageResult<GetObjectOutput> {
        self.client
            .get_object()
            .bucket(&self.config.bucket)
            .key(path)
            .send()
            .await
            .map_err(|error| {
                if error
                    .as_service_error()
                    .is_some_and(|error| error.is_no_such_key())
                {
                    StorageError::FileNotFound(path.to_owned())
                } else {
                    read_failure(error)
                }
            })
    }

    async fn list_pages(&self, prefix: &str, page_size: i32) -> StorageResult<Vec<String>> {
        let mut pages = self
            .client
            .list_objects_v2()
            .bucket(&self.config.bucket)
            .prefix(prefix)
            .into_paginator()
            .page_size(page_size)
            .send();
        let mut files = Vec::new();
        while let Some(page) = pages.next().await {
            let page = page.map_err(|e| StorageError::Other(e.to_string()))?;
            files.extend(
                page.contents()
                    .iter()
                    .filter_map(|object| object.key().map(str::to_owned)),
            );
        }
        Ok(files)
    }

    /// Get S3 client configuration
    fn client_config(&self) -> String {
        format!(
            "Bucket: {}, Region: {}, Endpoint: {:?}",
            self.config.bucket, self.config.region, self.config.endpoint
        )
    }
}

#[async_trait]
impl Storage for S3Storage {
    async fn put_if_absent(&self, path: &str, contents: Vec<u8>) -> StorageResult<Option<bool>> {
        // S3-compatible endpoints may accept but ignore conditional writes.
        // Offer this guarantee only through the hosted S3 endpoint contract.
        if self.config.endpoint.is_some() {
            return Ok(None);
        }
        let response = self
            .client
            .put_object()
            .bucket(&self.config.bucket)
            .key(path)
            .body(ByteStream::from(contents))
            .if_none_match("*")
            .send()
            .await;
        match response {
            Ok(_) => Ok(Some(true)),
            Err(error)
                if error
                    .raw_response()
                    .is_some_and(|response| response.status().as_u16() == 412) =>
            {
                Ok(Some(false))
            }
            Err(_) => Err(StorageError::Other("S3 conditional put failed".into())),
        }
    }
    async fn put(&self, path: &str, contents: Vec<u8>) -> Result<(), StorageError> {
        self.put_object(path, contents, None).await
    }

    async fn put_with_content_type(
        &self,
        path: &str,
        contents: Vec<u8>,
        content_type: &str,
    ) -> Result<(), StorageError> {
        self.put_object(path, contents, Some(content_type)).await
    }

    async fn get(&self, path: &str) -> Result<Vec<u8>, StorageError> {
        let response = self.get_object(path).await?;
        let bytes = response
            .body
            .collect()
            .await
            .map_err(|error| StorageError::Other(error.to_string()))?;
        Ok(bytes.to_vec())
    }

    async fn get_bounded(&self, path: &str, limit: usize) -> Result<Vec<u8>, StorageError> {
        let mut response = self.get_object(path).await?;
        if response
            .content_length()
            .and_then(|length| u64::try_from(length).ok())
            .is_some_and(|length| length > limit as u64)
        {
            return Err(StorageError::ReadLimit { limit });
        }

        let mut contents = Vec::new();
        while let Some(chunk) = response
            .body
            .try_next()
            .await
            .map_err(|error| StorageError::Other(error.to_string()))?
        {
            if chunk.len() > limit - contents.len() {
                return Err(StorageError::ReadLimit { limit });
            }
            contents.extend_from_slice(&chunk);
        }
        Ok(contents)
    }

    async fn delete(&self, path: &str) -> Result<(), StorageError> {
        tracing::debug!(
            path = %path,
            bucket = %self.config.bucket,
            "Deleting from S3"
        );

        self.client
            .delete_object()
            .bucket(&self.config.bucket)
            .key(path)
            .send()
            .await
            .map_err(|e| StorageError::Other(e.to_string()))?;

        Ok(())
    }

    async fn exists(&self, path: &str) -> Result<bool, StorageError> {
        match self
            .client
            .head_object()
            .bucket(&self.config.bucket)
            .key(path)
            .send()
            .await
        {
            Ok(_) => Ok(true),
            Err(e) => {
                // head_object on a missing key returns a typed NotFound; the Display
                // string is just "service error", so match the service error instead.
                if e.as_service_error()
                    .map(|se| se.is_not_found())
                    .unwrap_or(false)
                {
                    Ok(false)
                } else {
                    Err(read_failure(e))
                }
            }
        }
    }

    async fn size(&self, path: &str) -> Result<u64, StorageError> {
        let resp = self
            .client
            .head_object()
            .bucket(&self.config.bucket)
            .key(path)
            .send()
            .await
            .map_err(|e| {
                // Typed not-found detection (see get/exists): the Display string is
                // just "service error" for a 404, so string matching would misfire.
                if e.as_service_error()
                    .map(|se| se.is_not_found())
                    .unwrap_or(false)
                {
                    StorageError::FileNotFound(path.to_string())
                } else {
                    read_failure(e)
                }
            })?;

        Ok(resp.content_length().unwrap_or(0) as u64)
    }

    async fn list(&self, prefix: &str) -> Result<Vec<String>, StorageError> {
        tracing::debug!(
            prefix = %prefix,
            bucket = %self.config.bucket,
            "Listing S3 objects"
        );

        self.list_pages(prefix, 1000).await
    }

    fn url(&self, path: &str) -> String {
        // Object keys are unescaped UTF-8. Preserve path delimiters while
        // encoding reserved characters such as '?' and '#' as key data.
        use std::fmt::Write;
        let mut url = format!("{}/", self.base_url);
        for byte in path.bytes() {
            match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                    url.push(char::from(byte));
                }
                _ => write!(url, "%{byte:02X}").expect("writing to String cannot fail"),
            }
        }
        url
    }

    async fn last_modified(&self, path: &str) -> Result<Option<Timestamp>, StorageError> {
        let resp = self
            .client
            .head_object()
            .bucket(&self.config.bucket)
            .key(path)
            .send()
            .await
            .map_err(|e| {
                if e.as_service_error().is_some_and(|err| err.is_not_found()) {
                    StorageError::FileNotFound(path.to_string())
                } else {
                    read_failure(e)
                }
            })?;

        Ok(resp.last_modified().and_then(|modified| {
            Timestamp::new(modified.secs(), modified.subsec_nanos() as i32).ok()
        }))
    }

    async fn temporary_url(
        &self,
        path: &str,
        expires_in: Duration,
    ) -> Result<Option<String>, StorageError> {
        let url = self.signed_url(path, expires_in).await?;
        Ok(Some(url))
    }

    async fn temporary_upload_url(
        &self,
        path: &str,
        expires_in: Duration,
        content_type: Option<&str>,
    ) -> StorageResult<Option<crate::TemporaryUpload>> {
        use axum::http::{HeaderMap, HeaderName, HeaderValue};

        let lifetime = aws_sdk_s3::presigning::PresigningConfig::expires_in(expires_in)
            .map_err(|error| StorageError::Other(error.to_string()))?;
        let request = self
            .client
            .put_object()
            .bucket(&self.config.bucket)
            .key(path)
            .set_content_type(content_type.map(str::to_owned))
            .presigned(lifetime)
            .await
            .map_err(|_| StorageError::Other("Could not sign S3 upload".into()))?;
        let mut headers = HeaderMap::new();
        for (name, value) in request.headers() {
            let invalid = |_| StorageError::Other("Invalid presigned upload header".into());
            let name = HeaderName::from_bytes(name.as_bytes()).map_err(invalid)?;
            let value = HeaderValue::from_str(value)
                .map_err(|_| StorageError::Other("Invalid presigned upload header".into()))?;
            headers.append(name, value);
        }
        Ok(Some(crate::TemporaryUpload {
            url: request.uri().to_owned(),
            headers,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_s3_config() {
        let config = S3Config {
            bucket: "test-bucket".to_string(),
            region: "us-east-1".to_string(),
            endpoint: None,
            access_key: "access".to_string(),
            secret_key: "secret".to_string(),
            path_style: false,
        };

        let storage = S3Storage::new(config).await.unwrap();
        assert_eq!(
            storage.url("test.txt"),
            "https://s3.us-east-1.amazonaws.com/test-bucket/test.txt"
        );
    }

    #[tokio::test]
    async fn test_s3_with_endpoint() {
        let config = S3Config {
            bucket: "test-bucket".to_string(),
            region: "us-east-1".to_string(),
            endpoint: Some("http://127.0.0.1:9000/".to_string()),
            access_key: "minioadmin".to_string(),
            secret_key: "minioadmin".to_string(),
            path_style: true,
        };

        for endpoint in [
            "http://localhost:9000/",
            "http://minio.invalid:9000/",
            "http://192.0.2.1/",
        ] {
            let mut unsafe_config = config.clone();
            unsafe_config.endpoint = Some(endpoint.to_owned());
            assert!(S3Storage::new(unsafe_config).await.is_err());
        }
        let storage = S3Storage::new(config).await.unwrap();
        assert_eq!(
            storage.url("test.txt"),
            "http://127.0.0.1:9000/test-bucket/test.txt"
        );
        assert_eq!(
            storage.url("public/a b+#?%/é.txt"),
            "http://127.0.0.1:9000/test-bucket/public/a%20b%2B%23%3F%25/%C3%A9.txt"
        );
    }

    #[tokio::test]
    async fn test_signed_url() {
        let config = S3Config {
            bucket: "test-bucket".to_string(),
            region: "us-east-1".to_string(),
            endpoint: None,
            access_key: "access".to_string(),
            secret_key: "secret".to_string(),
            path_style: false,
        };

        let storage = S3Storage::new(config).await.unwrap();
        let url = storage
            .signed_url("test.txt", Duration::from_secs(3600))
            .await;
        let url = url.expect("presigning is an offline operation");
        assert!(url.contains("X-Amz-Expires=3600"));
        assert!(url.contains("X-Amz-Signature="));
        let upload = storage
            .temporary_upload_url(
                "test image.png",
                Duration::from_secs(300),
                Some("image/png"),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(upload.url.contains("test%20image.png"));
        assert!(upload.url.contains("X-Amz-Expires=300"));
        assert_eq!(upload.headers["content-type"], "image/png");
    }

    #[tokio::test]
    #[ignore = "requires a disposable plaintext loopback S3 fixture"]
    async fn presigned_upload_roundtrips_through_the_s3_http_endpoint() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let address: std::net::SocketAddr =
            std::env::var("RF_S3_TEST_ADDR").unwrap().parse().unwrap();
        assert!(address.ip().is_loopback());
        let disk = S3Storage::new(S3Config {
            bucket: "test-bucket".into(),
            region: "us-east-1".into(),
            endpoint: Some(format!("http://{address}")),
            access_key: "minioadmin".into(),
            secret_key: "minioadmin".into(),
            path_style: true,
        })
        .await
        .unwrap();
        let key = format!("fixture/{}/uploaded file.txt", uuid::Uuid::new_v4());
        let grant = disk
            .temporary_upload_url(&key, Duration::from_secs(30), Some("text/plain"))
            .await
            .unwrap()
            .unwrap();
        let uri: axum::http::Uri = grant.url.parse().unwrap();
        let mut request = format!(
            "PUT {} HTTP/1.1\r\nHost: {address}\r\nContent-Length: 7\r\nConnection: close\r\n",
            uri.path_and_query().unwrap()
        );
        for (name, value) in &grant.headers {
            if name != axum::http::header::HOST {
                request.push_str(&format!("{name}: {}\r\n", value.to_str().unwrap()));
            }
        }
        request.push_str("\r\nfixture");
        let mut socket = tokio::net::TcpStream::connect(address).await.unwrap();
        socket.write_all(request.as_bytes()).await.unwrap();
        let mut response = Vec::new();
        let _ = (&mut socket)
            .take(1024)
            .read_to_end(&mut response)
            .await
            .unwrap();
        assert!(
            response.starts_with(b"HTTP/1.1 200"),
            "{}",
            String::from_utf8_lossy(&response)
        );
        assert_eq!(disk.get(&key).await.unwrap(), b"fixture");
        disk.delete(&key).await.unwrap();
    }

    #[tokio::test]
    async fn read_failover_recognizes_an_unavailable_s3_socket() {
        use crate::{LocalStorage, ReadThroughStorage};
        use std::sync::Arc;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let primary = Arc::new(
            S3Storage::new(S3Config {
                bucket: "test-bucket".into(),
                region: "us-east-1".into(),
                endpoint: Some(format!("http://{address}")),
                access_key: "fixture-only".into(),
                secret_key: "fixture-only".into(),
                path_style: true,
            })
            .await
            .unwrap(),
        );
        let folder = tempfile::tempdir().unwrap();
        let secondary = Arc::new(LocalStorage::new(folder.path(), "").await.unwrap());
        secondary
            .put("fallback.txt", b"fallback".to_vec())
            .await
            .unwrap();
        let strict = ReadThroughStorage::new(primary.clone(), secondary.clone(), 0);
        assert!(strict.get("fallback.txt").await.is_err());
        let resilient = ReadThroughStorage::new(primary, secondary, 0).with_read_failover();
        assert_eq!(resilient.get("fallback.txt").await.unwrap(), b"fallback");
    }

    #[tokio::test]
    #[ignore = "requires a local S3-compatible test bucket at RF_S3_TEST_ADDR"]
    async fn test_s3_operations() {
        let address: std::net::SocketAddr = std::env::var("RF_S3_TEST_ADDR")
            .unwrap_or_else(|_| "127.0.0.1:9000".into())
            .parse()
            .expect("RF_S3_TEST_ADDR must specify a local IP address and port");
        assert!(
            address.ip().is_loopback(),
            "Use a loopback S3 test instance"
        );
        let private_ca = std::env::var_os("RF_S3_TEST_CA_PEM");
        let scheme = if private_ca.is_some() {
            "https"
        } else {
            "http"
        };
        let config = S3Config {
            bucket: "test-bucket".to_string(),
            region: "us-east-1".to_string(),
            endpoint: Some(format!("{scheme}://{address}")),
            access_key: "minioadmin".to_string(),
            secret_key: std::env::var("RF_S3_TEST_PASSWORD")
                .unwrap_or_else(|_| "minioadmin".into()),
            path_style: true,
        };

        let storage = if let Some(path) = private_ca {
            let roots = std::fs::read(path).unwrap();
            S3Storage::with_private_roots(config, &roots).await.unwrap()
        } else {
            S3Storage::new(config).await.unwrap()
        };
        let prefix = format!("rf-storage/{}/", uuid::Uuid::new_v4());
        let keys = ["a.txt", "b.txt", "c file.txt"].map(|name| format!("{prefix}{name}"));
        for key in &keys {
            storage.put(key, b"Hello".to_vec()).await.expect("S3 put");
        }
        let key = &keys[0];
        assert!(storage.exists(key).await.unwrap());
        assert_eq!(storage.get(key).await.unwrap(), b"Hello");
        assert_eq!(storage.size(key).await.unwrap(), 5);
        assert!(storage.last_modified(key).await.unwrap().is_some());
        let mut files = storage.list_pages(&prefix, 1).await.unwrap();
        files.sort();
        assert_eq!(files, keys, "all three pages must be returned");
        assert_eq!(storage.list(&prefix).await.unwrap().len(), 3);
        for key in &keys {
            storage.delete(key).await.unwrap();
        }
        assert!(!storage.exists(key).await.unwrap());
        assert!(matches!(
            storage.get(key).await,
            Err(StorageError::FileNotFound(_))
        ));
        assert!(matches!(
            storage.size(key).await,
            Err(StorageError::FileNotFound(_))
        ));
        assert!(matches!(
            storage.last_modified(key).await,
            Err(StorageError::FileNotFound(_))
        ));
        assert!(storage.list(&prefix).await.unwrap().is_empty());
    }

    /// Explicit live-cloud check. Use a dedicated test bucket and test credentials.
    #[tokio::test]
    #[ignore = "requires explicit AWS S3 test credentials and a dedicated bucket"]
    async fn test_real_aws_s3_operations() {
        let required = |key| {
            std::env::var(key)
                .ok()
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| panic!("set {key} for the S3 smoke test"))
        };
        let access_key = required("AWS_ACCESS_KEY_ID");
        let secret_key = required("AWS_SECRET_ACCESS_KEY");
        let region = required("AWS_REGION");
        let bucket = required("S3_TEST_BUCKET");

        let config = S3Config {
            bucket,
            region,
            endpoint: None, // Real AWS — no custom endpoint
            access_key,
            secret_key,
            path_style: false, // Virtual-hosted style for real AWS
        };

        let storage = S3Storage::new(config).await.expect("build S3 client");

        // Use a unique key so concurrent runs don't collide.
        let key = format!("rf_live_test/{}/smoke.txt", uuid::Uuid::new_v4());

        // Put
        storage
            .put(&key, b"RustForge live S3 smoke test".to_vec())
            .await
            .expect("S3 put");

        // Exists
        assert!(
            storage.exists(&key).await.expect("S3 exists"),
            "object should exist after put"
        );

        // Get
        let bytes = storage.get(&key).await.expect("S3 get");
        assert_eq!(bytes, b"RustForge live S3 smoke test");

        // Size
        let size = storage.size(&key).await.expect("S3 size");
        assert_eq!(size, b"RustForge live S3 smoke test".len() as u64);

        // Delete
        storage.delete(&key).await.expect("S3 delete");

        // Verify deleted
        assert!(
            !storage.exists(&key).await.expect("S3 exists after delete"),
            "object should be gone after delete"
        );

        eprintln!("Live AWS S3 round-trip passed");
    }
}
