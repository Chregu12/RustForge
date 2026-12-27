//! Bounded signed HTTP PUTs for local filesystem disks.

use crate::{LocalStorage, StorageError, StorageResult, TemporaryUpload};
use axum::{
    body::{to_bytes, Body},
    extract::{Query, State},
    http::{header, HeaderMap, Request, StatusCode, Uri},
    routing::put,
    Router,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::{sync::Arc, time::Duration};

pub(crate) struct LocalUploads {
    endpoint: Uri,
    key: Vec<u8>,
    max_bytes: usize,
}

#[derive(Serialize, Deserialize)]
struct Grant {
    path: String,
    expires: i64,
    content_type: Option<String>,
}

#[derive(Deserialize)]
struct Signed {
    grant: String,
    signature: String,
}

impl LocalStorage {
    /// Enable local upload grants on a dedicated HTTPS route. Explicit HTTP
    /// requires a loopback IP. Supply at least 32 random secret bytes.
    pub fn with_signed_uploads(
        mut self,
        endpoint: &str,
        key: impl AsRef<[u8]>,
        max_bytes: usize,
    ) -> StorageResult<Self> {
        let endpoint: Uri = endpoint.parse().map_err(|_| invalid_config())?;
        let host = endpoint.host().ok_or_else(invalid_config)?;
        let local = host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback());
        if !(endpoint.scheme_str() == Some("https")
            || (endpoint.scheme_str() == Some("http") && local))
            || endpoint
                .authority()
                .is_some_and(|authority| authority.as_str().contains('@'))
            || endpoint.query().is_some()
            || !endpoint.path().starts_with('/')
            || endpoint.path() == "/"
            || !endpoint
                .path()
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"/_-".contains(&byte))
            || key.as_ref().len() < 32
            || max_bytes == 0
        {
            return Err(invalid_config());
        }
        self.signed_uploads = Some(LocalUploads {
            endpoint,
            key: key.as_ref().to_vec(),
            max_bytes,
        });
        Ok(self)
    }

    /// Mount the method-bound upload route. Authorization takes place before
    /// granting a URL, and the route accepts the signed URL as a bearer grant.
    pub fn upload_router(self: Arc<Self>) -> StorageResult<Router> {
        let path = self
            .signed_uploads
            .as_ref()
            .ok_or_else(invalid_config)?
            .endpoint
            .path()
            .to_owned();
        Ok(Router::new().route(&path, put(upload)).with_state(self))
    }
}

impl LocalUploads {
    pub(crate) fn sign(
        &self,
        path: &str,
        lifetime: Duration,
        content_type: Option<&str>,
    ) -> StorageResult<TemporaryUpload> {
        if path.is_empty()
            || path.len() > 1024
            || lifetime.as_secs() == 0
            || lifetime.as_secs() > 3600
        {
            return Err(StorageError::InvalidPath(
                "Invalid local upload key or lifetime".into(),
            ));
        }
        let key_path = crate::local_path::relative_key(path)?;
        if key_path.as_os_str().is_empty() || path.ends_with('/') {
            return Err(StorageError::InvalidPath(
                "Expected a local upload file key".into(),
            ));
        }
        let mut headers = HeaderMap::new();
        if let Some(content_type) = content_type {
            let value =
                header::HeaderValue::from_str(content_type).map_err(|_| invalid_config())?;
            if content_type.len() > 256 || value.to_str().is_err() {
                return Err(invalid_config());
            }
            headers.insert(header::CONTENT_TYPE, value);
        }
        let grant = Grant {
            path: path.into(),
            expires: jiff::Timestamp::now().as_millisecond() + lifetime.as_millis() as i64,
            content_type: content_type.map(str::to_owned),
        };
        let encoded =
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&grant).map_err(|_| invalid_config())?);
        let mut signer = self.signer();
        signer.update(encoded.as_bytes());
        let signature = URL_SAFE_NO_PAD.encode(signer.finalize().into_bytes());
        Ok(TemporaryUpload {
            url: format!("{}?grant={encoded}&signature={signature}", self.endpoint),
            headers,
        })
    }

    fn signer(&self) -> Hmac<Sha256> {
        let mut signer =
            Hmac::<Sha256>::new_from_slice(&self.key).expect("HMAC accepts any key length");
        signer.update(b"rustforge/local-upload/v1\0PUT\0");
        signer.update(self.endpoint.to_string().as_bytes());
        signer.update(b"\0");
        signer
    }

    fn verify(&self, signed: Signed, headers: &HeaderMap) -> Result<Grant, StatusCode> {
        let denied = StatusCode::FORBIDDEN;
        if signed.grant.len() > 8192 || signed.signature.len() != 43 {
            return Err(denied);
        }
        let signature = URL_SAFE_NO_PAD
            .decode(signed.signature)
            .map_err(|_| denied)?;
        let mut signer = self.signer();
        signer.update(signed.grant.as_bytes());
        signer.verify_slice(&signature).map_err(|_| denied)?;
        let decoded = URL_SAFE_NO_PAD.decode(signed.grant).map_err(|_| denied)?;
        let grant: Grant = serde_json::from_slice(&decoded).map_err(|_| denied)?;
        if grant.expires <= jiff::Timestamp::now().as_millisecond() {
            return Err(denied);
        }
        if let Some(expected) = &grant.content_type {
            let mut types = headers.get_all(header::CONTENT_TYPE).iter();
            if types.next().and_then(|value| value.to_str().ok()) != Some(expected.as_str())
                || types.next().is_some()
            {
                return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
            }
        }
        Ok(grant)
    }
}

async fn upload(
    State(disk): State<Arc<LocalStorage>>,
    Query(signed): Query<Signed>,
    request: Request<Body>,
) -> Result<StatusCode, StatusCode> {
    let config = disk.signed_uploads.as_ref().ok_or(StatusCode::NOT_FOUND)?;
    let grant = config.verify(signed, request.headers())?;
    let remaining = grant.expires - jiff::Timestamp::now().as_millisecond();
    if remaining <= 0 {
        return Err(StatusCode::FORBIDDEN);
    }
    let body = tokio::time::timeout(
        Duration::from_millis(remaining as u64),
        to_bytes(request.into_body(), config.max_bytes),
    )
    .await
    .map_err(|_| StatusCode::FORBIDDEN)?
    .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
    if grant.expires <= jiff::Timestamp::now().as_millisecond() {
        return Err(StatusCode::FORBIDDEN);
    }
    match disk.publish_if_absent(&grant.path, body.to_vec()).await {
        Ok(true) => Ok(StatusCode::CREATED),
        Ok(false) => Err(StatusCode::CONFLICT),
        Err(StorageError::InvalidPath(_)) => Err(StatusCode::BAD_REQUEST),
        Err(_) => Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

fn invalid_config() -> StorageError {
    StorageError::Other("Invalid local upload configuration".into())
}
