//! S3-compatible storage backend

use crate::{Storage, StorageError, StorageResult};
use async_trait::async_trait;
use aws_sdk_s3::{
    config::{BehaviorVersion, Credentials, Region},
    error::SdkError,
    operation::head_object::HeadObjectOutput,
    primitives::ByteStream,
    Client,
};
use aws_smithy_types::timeout::TimeoutConfig;
use axum::http::Uri;
use jiff::Timestamp;
use std::{collections::HashSet, time::Duration};

const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(60);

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
    bucket: String,
    client: Client,
    base_url: String,
}

impl S3Storage {
    /// Create S3 storage without issuing a network request.
    pub async fn new(config: S3Config) -> StorageResult<Self> {
        if config.bucket.is_empty()
            || matches!(config.bucket.as_str(), "." | "..")
            || config.bucket.contains(['/', '\\', '?', '#', '@', '%'])
            || config
                .bucket
                .chars()
                .any(|ch| ch.is_whitespace() || ch.is_control())
        {
            return Err(StorageError::Other("Invalid S3 bucket".into()));
        }
        if config.region.is_empty()
            || !config
                .region
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            return Err(StorageError::Other("Invalid S3 region".into()));
        }
        if config.access_key.trim().is_empty() || config.secret_key.trim().is_empty() {
            return Err(StorageError::Other(
                "S3 access and secret keys are required".into(),
            ));
        }

        let base_url = if let Some(endpoint) = &config.endpoint {
            validate_endpoint(endpoint)?;
            format!("{}/{}", endpoint.trim_end_matches('/'), config.bucket)
        } else {
            format!(
                "https://s3.{}.amazonaws.com/{}",
                config.region, config.bucket
            )
        };

        let credentials = Credentials::new(
            config.access_key,
            config.secret_key,
            None,
            None,
            "rf-storage",
        );
        let timeouts = TimeoutConfig::builder()
            .connect_timeout(Duration::from_secs(3))
            .read_timeout(Duration::from_secs(10))
            .operation_attempt_timeout(Duration::from_secs(20))
            .operation_timeout(Duration::from_secs(45))
            .build();
        let mut sdk_config_builder = aws_sdk_s3::Config::builder()
            .credentials_provider(credentials)
            .region(Region::new(config.region))
            .force_path_style(config.path_style)
            .timeout_config(timeouts)
            .behavior_version(BehaviorVersion::latest());

        if let Some(endpoint) = config.endpoint {
            sdk_config_builder = sdk_config_builder.endpoint_url(endpoint);
        }

        Ok(Self {
            bucket: config.bucket,
            client: Client::from_conf(sdk_config_builder.build()),
            base_url,
        })
    }

    /// Verify that the configured bucket is accessible to the client's credentials.
    pub async fn check_bucket(&self) -> StorageResult<()> {
        self.client
            .head_bucket()
            .bucket(&self.bucket)
            .send()
            .await
            .map_err(|error| {
                if error
                    .as_service_error()
                    .is_some_and(|error| error.is_not_found())
                {
                    StorageError::FileNotFound(self.bucket.clone())
                } else {
                    sdk_error("HeadBucket", error)
                }
            })?;
        Ok(())
    }

    /// Download an object, rejecting it if its contents exceed `limit` bytes.
    ///
    /// The response body is consumed in chunks. A zero limit allows empty
    /// objects. A limit violation is reported as a storage error.
    pub async fn get_bounded(&self, path: &str, limit: usize) -> StorageResult<Vec<u8>> {
        validate_key(path, false)?;
        let response = self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(path)
            .send()
            .await
            .map_err(|error| {
                if error
                    .as_service_error()
                    .is_some_and(|error| error.is_no_such_key())
                {
                    StorageError::FileNotFound(path.into())
                } else {
                    sdk_error("GetObject", error)
                }
            })?;

        if let Some(length) = response.content_length() {
            let length = usize::try_from(length).map_err(|_| download_limit_error(limit))?;
            if length > limit {
                return Err(download_limit_error(limit));
            }
        }

        tokio::time::timeout(DOWNLOAD_TIMEOUT, read_body(response.body, limit))
            .await
            .map_err(|_| StorageError::Other("S3 download body timed out".into()))?
    }

    /// Generate signed URL for temporary access.
    pub async fn signed_url(&self, path: &str, expires_in: Duration) -> StorageResult<String> {
        validate_key(path, false)?;
        let presigning_config = aws_sdk_s3::presigning::PresigningConfig::expires_in(expires_in)
            .map_err(|_| StorageError::Other("Invalid S3 signed URL expiration".into()))?;

        let presigned_request = self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(path)
            .presigned(presigning_config)
            .await
            .map_err(|_| StorageError::Other("S3 GetObject presigning failed".into()))?;

        Ok(presigned_request.uri().to_string())
    }

    async fn head_object(&self, path: &str) -> StorageResult<HeadObjectOutput> {
        validate_key(path, false)?;
        self.client
            .head_object()
            .bucket(&self.bucket)
            .key(path)
            .send()
            .await
            .map_err(|error| {
                if error
                    .as_service_error()
                    .is_some_and(|error| error.is_not_found())
                {
                    StorageError::FileNotFound(path.into())
                } else {
                    sdk_error("HeadObject", error)
                }
            })
    }
}

fn validate_endpoint(endpoint: &str) -> StorageResult<()> {
    let invalid = || {
        StorageError::Other(
            "Invalid S3 endpoint; expected an HTTP(S) URL without credentials, query or fragment"
                .into(),
        )
    };
    if endpoint.contains(['?', '#']) {
        return Err(invalid());
    }
    let uri = endpoint.parse::<Uri>().map_err(|_| invalid())?;
    let authority = uri.authority().ok_or_else(invalid)?;
    let host = authority.host();
    let port = authority.as_str().strip_prefix(host).ok_or_else(invalid)?;
    if !matches!(uri.scheme_str(), Some("http" | "https"))
        || host.is_empty()
        || authority.as_str().contains('@')
        || (!port.is_empty()
            && port
                .strip_prefix(':')
                .and_then(|port| port.parse::<u16>().ok())
                .is_none_or(|port| port == 0))
    {
        return Err(invalid());
    }
    Ok(())
}

fn validate_key(path: &str, allow_empty: bool) -> StorageResult<()> {
    if (!allow_empty && path.is_empty())
        || path.len() > 1024
        || path.starts_with('/')
        || path.contains('\\')
        || path.chars().any(char::is_control)
        || path.split('/').any(|segment| matches!(segment, "." | ".."))
    {
        return Err(StorageError::InvalidPath("Invalid S3 object key".into()));
    }
    Ok(())
}

fn sdk_error<E>(operation: &str, error: SdkError<E>) -> StorageError {
    if let Some(response) = error.raw_response() {
        let status = response.status().as_u16();
        StorageError::Other(format!("S3 {operation} failed (HTTP {status})"))
    } else if matches!(error, SdkError::TimeoutError(_)) {
        StorageError::Other(format!("S3 {operation} timed out"))
    } else {
        StorageError::Other(format!("S3 {operation} failed"))
    }
}

fn download_limit_error(limit: usize) -> StorageError {
    StorageError::Other(format!("S3 object exceeds download limit of {limit} bytes"))
}

async fn read_body(mut body: ByteStream, limit: usize) -> StorageResult<Vec<u8>> {
    let mut contents = Vec::new();
    while let Some(chunk) = body.next().await {
        let chunk =
            chunk.map_err(|_| StorageError::Other("S3 GetObject body read failed".into()))?;
        if chunk.len() > limit - contents.len() {
            return Err(download_limit_error(limit));
        }
        let len = contents.len() + chunk.len();
        if len > contents.capacity() {
            let capacity = contents.capacity().saturating_mul(2).max(len).min(limit);
            contents
                .try_reserve_exact(capacity - contents.len())
                .map_err(|_| StorageError::Other("Could not allocate S3 download buffer".into()))?;
        }
        contents.extend_from_slice(&chunk);
    }
    Ok(contents)
}

#[async_trait]
impl Storage for S3Storage {
    async fn put(&self, path: &str, contents: Vec<u8>) -> StorageResult<()> {
        validate_key(path, false)?;
        self.client
            .put_object()
            .bucket(&self.bucket)
            .key(path)
            .body(ByteStream::from(contents))
            .send()
            .await
            .map_err(|error| sdk_error("PutObject", error))?;
        Ok(())
    }

    async fn get(&self, path: &str) -> StorageResult<Vec<u8>> {
        self.get_bounded(path, usize::MAX).await
    }

    async fn delete(&self, path: &str) -> StorageResult<()> {
        validate_key(path, false)?;
        self.client
            .delete_object()
            .bucket(&self.bucket)
            .key(path)
            .send()
            .await
            .map_err(|error| sdk_error("DeleteObject", error))?;
        Ok(())
    }

    async fn exists(&self, path: &str) -> StorageResult<bool> {
        match self.head_object(path).await {
            Ok(_) => Ok(true),
            Err(StorageError::FileNotFound(_)) => Ok(false),
            Err(error) => Err(error),
        }
    }

    async fn size(&self, path: &str) -> StorageResult<u64> {
        self.head_object(path)
            .await?
            .content_length()
            .and_then(|length| u64::try_from(length).ok())
            .ok_or_else(|| StorageError::Other("S3 object has no valid content length".into()))
    }

    async fn list(&self, prefix: &str) -> StorageResult<Vec<String>> {
        validate_key(prefix, true)?;
        let mut files = Vec::new();
        let mut token = None;
        let mut seen_tokens = HashSet::new();

        loop {
            let response = self
                .client
                .list_objects_v2()
                .bucket(&self.bucket)
                .prefix(prefix)
                .set_continuation_token(token)
                .send()
                .await
                .map_err(|error| sdk_error("ListObjectsV2", error))?;

            files.extend(
                response
                    .contents()
                    .iter()
                    .filter_map(|object| object.key().map(str::to_owned)),
            );
            if !response.is_truncated().unwrap_or(false) {
                return Ok(files);
            }
            let next = response
                .next_continuation_token()
                .filter(|token| !token.is_empty())
                .ok_or_else(|| {
                    StorageError::Other("S3 list omitted its continuation token".into())
                })?;
            if !seen_tokens.insert(next.to_owned()) {
                return Err(StorageError::Other(
                    "S3 list repeated its continuation token".into(),
                ));
            }
            token = Some(next.to_owned());
        }
    }

    /// Build a public URL. An invalid object key yields an empty string.
    fn url(&self, path: &str) -> String {
        if validate_key(path, false).is_err() {
            return String::new();
        }
        crate::storage_manager::encoded_url(&self.base_url, path)
    }

    async fn last_modified(&self, path: &str) -> StorageResult<Option<jiff::Timestamp>> {
        Ok(self
            .head_object(path)
            .await?
            .last_modified()
            .and_then(|modified| {
                Timestamp::new(modified.secs(), modified.subsec_nanos() as i32).ok()
            }))
    }

    async fn temporary_url(
        &self,
        path: &str,
        expires_in: Duration,
    ) -> StorageResult<Option<String>> {
        self.signed_url(path, expires_in).await.map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> S3Config {
        S3Config {
            bucket: "test-bucket".to_owned(),
            region: "us-east-1".to_owned(),
            endpoint: None,
            access_key: "access".to_owned(),
            secret_key: "secret".to_owned(),
            path_style: true,
        }
    }

    #[tokio::test]
    async fn invalid_config_does_not_reveal_credentials() {
        let invalid = [
            S3Config {
                bucket: String::new(),
                ..test_config()
            },
            S3Config {
                region: " ".to_owned(),
                ..test_config()
            },
            S3Config {
                access_key: String::new(),
                ..test_config()
            },
            S3Config {
                secret_key: String::new(),
                ..test_config()
            },
        ];
        for config in invalid {
            assert!(S3Storage::new(config).await.is_err());
        }
        for endpoint in [
            "not-a-url",
            "http://secret-user:secret-pass@localhost:9000",
            "http://localhost:99999",
            "http://localhost:abc",
            "http://localhost:9000?token=secret-pass",
            "http://localhost:9000#secret-pass",
            "ftp://localhost",
        ] {
            let config = S3Config {
                endpoint: Some(endpoint.to_owned()),
                ..test_config()
            };
            let error = S3Storage::new(config)
                .await
                .err()
                .expect("invalid endpoint");
            assert_eq!(
                error.to_string(),
                "Storage error: Invalid S3 endpoint; expected an HTTP(S) URL without credentials, query or fragment"
            );
        }
    }

    #[tokio::test]
    async fn s3_driver_handles_pagination_not_found_and_bounded_downloads() {
        use axum::{
            body::{Body, Bytes},
            extract::Request,
            http::{Method, StatusCode},
            response::Response,
            Router,
        };
        use std::convert::Infallible;

        let router = Router::new().fallback(|request: Request| async move {
            let query = request.uri().query();
            let path = request.uri().path().trim_end_matches('/');
            let mut status = StatusCode::OK;
            let body = match (request.method(), path) {
                (&Method::HEAD, "/test-bucket") => Body::empty(),
                (&Method::HEAD, "/test-bucket/missing") => {
                    status = StatusCode::NOT_FOUND;
                    Body::empty()
                }
                (&Method::GET, "/test-bucket/missing") => {
                    status = StatusCode::NOT_FOUND;
                    Body::from("<Error><Code>NoSuchKey</Code></Error>")
                }
                (&Method::GET, "/test-bucket/empty") => Body::empty(),
                (&Method::GET, "/test-bucket/known") => Body::from("12345"),
                (&Method::GET, "/test-bucket/chunked") => Body::from_stream(
                    futures::stream::iter(["abc", "de"].map(|part| {
                        Ok::<_, Infallible>(Bytes::from_static(part.as_bytes()))
                    })),
                ),
                (&Method::GET, "/test-bucket") => {
                    let query = query.unwrap();
                    assert!(query.contains("prefix=nested%2F"));
                    if query.contains("continuation-token=page-2") {
                        Body::from(
                            "<ListBucketResult><IsTruncated>false</IsTruncated>
                             <Contents><Key>nested/second</Key></Contents></ListBucketResult>",
                        )
                    } else {
                        assert!(!query.contains("continuation-token"));
                        Body::from(
                            "<ListBucketResult><IsTruncated>true</IsTruncated>
                             <Contents><Key>nested/first</Key></Contents>
                             <NextContinuationToken>page-2</NextContinuationToken></ListBucketResult>",
                        )
                    }
                }
                _ => {
                    status = StatusCode::BAD_REQUEST;
                    Body::empty()
                }
            };
            Response::builder().status(status).body(body).unwrap()
        });

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let storage = S3Storage::new(S3Config {
            endpoint: Some(endpoint),
            ..test_config()
        })
        .await
        .unwrap();

        storage.check_bucket().await.unwrap();
        assert_eq!(
            storage.list("nested/").await.unwrap(),
            ["nested/first", "nested/second"]
        );
        assert!(matches!(
            storage.get("missing").await,
            Err(StorageError::FileNotFound(_))
        ));
        assert!(matches!(
            storage.last_modified("missing").await,
            Err(StorageError::FileNotFound(_))
        ));
        assert!(matches!(
            storage.size("missing").await,
            Err(StorageError::FileNotFound(_))
        ));
        assert!(!storage.exists("missing").await.unwrap());
        assert_eq!(storage.get_bounded("empty", 0).await.unwrap(), b"");
        assert_eq!(storage.get_bounded("known", 5).await.unwrap(), b"12345");
        assert!(storage
            .get_bounded("known", 4)
            .await
            .unwrap_err()
            .to_string()
            .contains("download limit"));
        assert_eq!(storage.get_bounded("chunked", 5).await.unwrap(), b"abcde");
        assert!(storage
            .get_bounded("chunked", 4)
            .await
            .unwrap_err()
            .to_string()
            .contains("download limit"));
        assert!(matches!(
            storage.get_bounded("", 10).await,
            Err(StorageError::InvalidPath(_))
        ));
        assert!(storage
            .url("folder/résumé #1.txt")
            .ends_with("/folder/r%C3%A9sum%C3%A9%20%231.txt"));
        assert!(storage.url("../neighbor").is_empty());

        server.abort();
    }

    /// Helper to check if S3/MinIO is available for testing
    async fn s3_available() -> bool {
        tokio::net::TcpStream::connect("127.0.0.1:9000")
            .await
            .is_ok()
    }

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
            endpoint: Some("http://localhost:9000".to_string()),
            access_key: "minioadmin".to_string(),
            secret_key: "minioadmin".to_string(),
            path_style: true,
        };

        let storage = S3Storage::new(config).await.unwrap();
        assert_eq!(
            storage.url("test.txt"),
            "http://localhost:9000/test-bucket/test.txt"
        );
    }

    #[tokio::test]
    async fn test_signed_url() {
        if !s3_available().await {
            eprintln!("⏭️  Skipping test_signed_url: MinIO/S3 not available");
            eprintln!("   Start services with: ./scripts/test-env-up.sh");
            return;
        }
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
        assert!(url.is_ok());
    }

    #[tokio::test]
    async fn test_s3_operations() {
        if !s3_available().await {
            eprintln!("Skipping test_s3_operations: MinIO/S3 not available");
            eprintln!("   Start services with: ./scripts/test-env-up.sh");
            return;
        }
        let config = S3Config {
            bucket: "test-bucket".to_string(),
            region: "us-east-1".to_string(),
            endpoint: Some("http://localhost:9000".to_string()),
            access_key: "minioadmin".to_string(),
            secret_key: "minioadmin".to_string(),
            path_style: true,
        };

        let storage = S3Storage::new(config).await.unwrap();

        // Test put
        let result = storage.put("test.txt", b"Hello".to_vec()).await;
        assert!(result.is_ok());

        // Test exists
        let exists = storage.exists("test.txt").await.unwrap();
        assert!(exists);

        // Test get
        let contents = storage.get("test.txt").await.unwrap();
        assert_eq!(contents, b"Hello");

        // Test size
        let size = storage.size("test.txt").await.unwrap();
        assert_eq!(size, 5);

        // Test delete
        let result = storage.delete("test.txt").await;
        assert!(result.is_ok());

        // Verify deleted
        let exists = storage.exists("test.txt").await.unwrap();
        assert!(!exists);
    }

    /// Real AWS S3 integration test — env-gated, skips when credentials absent.
    ///
    /// Required environment variables (set via GitHub secrets in the live-cloud
    /// CI job, or exported locally):
    ///
    ///   AWS_ACCESS_KEY_ID      — AWS IAM key with S3:Put/Get/Delete on the bucket
    ///   AWS_SECRET_ACCESS_KEY  — corresponding secret
    ///   AWS_REGION             — region where the bucket lives (e.g. us-east-1)
    ///   S3_TEST_BUCKET         — name of a pre-existing bucket to use for tests
    ///
    /// The test writes, reads, and deletes a short-lived key
    /// `rf_live_test/<pid>/smoke.txt` so it leaves no permanent objects even if
    /// a previous run was interrupted.
    #[tokio::test]
    async fn test_real_aws_s3_operations() {
        let access_key = match std::env::var("AWS_ACCESS_KEY_ID") {
            Ok(v) if !v.is_empty() => v,
            _ => {
                eprintln!("Skipping test_real_aws_s3_operations: AWS_ACCESS_KEY_ID not set");
                eprintln!(
                    "  Set AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY, AWS_REGION, S3_TEST_BUCKET"
                );
                eprintln!("  See docs/live-cloud-ci.md for the full secrets setup guide.");
                return;
            }
        };
        let secret_key = std::env::var("AWS_SECRET_ACCESS_KEY").unwrap_or_default();
        let region = std::env::var("AWS_REGION").unwrap_or_else(|_| "us-east-1".to_string());
        let bucket = match std::env::var("S3_TEST_BUCKET") {
            Ok(v) if !v.is_empty() => v,
            _ => {
                eprintln!("Skipping test_real_aws_s3_operations: S3_TEST_BUCKET not set");
                return;
            }
        };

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
        let key = format!("rf_live_test/{}/smoke.txt", std::process::id());

        // Clean up any stale object from a crashed previous run.
        let _ = storage.delete(&key).await;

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

        eprintln!("Live AWS S3 round-trip PASSED (bucket: {key})");
    }
}
