//! Laravel Mix production manifest support.

use crate::{production, ViteResult};
use axum::{
    body::Bytes,
    extract::{OriginalUri, Path as UrlPath, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, path::Path, sync::Arc};

struct MixFile {
    version: String,
    bytes: Bytes,
}

/// Immutable snapshot of a trusted webpack/Laravel Mix build. The Axum
/// router serves only manifest-listed files underneath `/mix/`.
pub struct MixAssets {
    files: Arc<HashMap<String, MixFile>>,
    version: String,
}

impl MixAssets {
    pub async fn load(public: impl AsRef<Path>) -> ViteResult<Self> {
        let root = tokio::fs::canonicalize(public).await?;
        let manifest = production::read_local(&root, "mix-manifest.json", 256 * 1024).await?;
        let entries: HashMap<String, String> = serde_json::from_slice(&manifest)
            .map_err(|error| production::manifest_error(error.to_string()))?;
        let mut remaining = 64 * 1024 * 1024;
        let mut files = HashMap::new();
        for (name, target) in entries {
            let path = name
                .strip_prefix('/')
                .filter(|path| valid_path(path))
                .ok_or_else(|| production::manifest_error("invalid Mix entry name"))?;
            let (target, version) = target.split_once("?id=").ok_or_else(|| {
                production::manifest_error("enable versioning in the Mix production build")
            })?;
            if target != name
                || version.is_empty()
                || version.len() > 128
                || !version.bytes().all(|byte| byte.is_ascii_hexdigit())
            {
                return Err(production::manifest_error("invalid Mix asset target"));
            }
            let bytes =
                production::read_local(&root, path, remaining.min(16 * 1024 * 1024)).await?;
            remaining -= bytes.len();
            files.insert(
                path.to_owned(),
                MixFile {
                    version: version.to_owned(),
                    bytes,
                },
            );
        }
        Ok(Self {
            files: Arc::new(files),
            version: format!("{:x}", Sha256::digest(&manifest)),
        })
    }

    /// Resolve a logical Mix path such as `/js/app.js` to its versioned URL.
    pub fn url(&self, name: &str) -> Option<String> {
        let path = name.strip_prefix('/').unwrap_or(name);
        Some(format!("/mix/{path}?id={}", self.files.get(path)?.version))
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn router(&self) -> Router {
        Router::new()
            .route("/mix/{*asset}", get(serve_asset))
            .with_state(self.files.clone())
    }
}

fn valid_path(path: &str) -> bool {
    path.split('/').all(|part| {
        !part.is_empty()
            && !part.starts_with('.')
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
    })
}

async fn serve_asset(
    State(files): State<Arc<HashMap<String, MixFile>>>,
    UrlPath(path): UrlPath<String>,
    OriginalUri(uri): OriginalUri,
) -> Response {
    let Some(file) = files.get(&path) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if uri.query().and_then(|query| query.strip_prefix("id=")) != Some(file.version.as_str()) {
        return StatusCode::NOT_FOUND.into_response();
    }
    (
        [
            (header::CONTENT_TYPE, production::media_type(&path)),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
        ],
        file.bytes.clone(),
    )
        .into_response()
}
