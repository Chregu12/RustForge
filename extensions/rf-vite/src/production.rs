//! Serve a Vite production build with no Node process at runtime.

use crate::{ManifestEntry, ViteError, ViteResult};
use axum::{
    body::Bytes,
    extract::{Path as UrlPath, State},
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fmt::Write as _,
    path::Path,
    sync::Arc,
};
use tokio::{fs, io::AsyncReadExt};

const MAX_MANIFEST_BYTES: usize = 256 * 1024;
const MAX_ASSET_BYTES: usize = 16 * 1024 * 1024;
const MAX_BUILD_BYTES: usize = 64 * 1024 * 1024;

type Files = Arc<HashMap<String, Asset>>;

struct Asset {
    bytes: Bytes,
    media_type: &'static str,
}

/// Trusted local build artifacts and the corresponding HTML tags.
///
/// The build directory contains `.vite/manifest.json` and the emitted
/// `assets/` directory. Mount the router at the application origin root.
pub struct ProductionAssets {
    tags: Vec<AssetTag>,
    version: String,
    router: Router,
}

#[derive(Clone, Copy)]
enum TagKind {
    Script,
    Style,
    ModulePreload,
}

struct AssetTag {
    kind: TagKind,
    url: String,
    integrity: Option<String>,
}

impl AssetTag {
    fn write(&self, html: &mut String, nonce: Option<&str>) {
        let (prefix, ending) = match self.kind {
            TagKind::Script => (r#"<script type="module" src=""#, "></script>"),
            TagKind::Style => (r#"<link rel="stylesheet" href=""#, ">"),
            TagKind::ModulePreload => (r#"<link rel="modulepreload" href=""#, ">"),
        };
        let _ = write!(html, r#"{prefix}{}""#, self.url);
        if let Some(nonce) = nonce {
            let _ = write!(html, r#" nonce="{nonce}""#);
        }
        if let Some(integrity) = &self.integrity {
            let _ = write!(html, r#" integrity="{integrity}" crossorigin="anonymous""#);
        }
        html.push_str(ending);
    }
}

impl ProductionAssets {
    /// Load assets for a JavaScript entry such as `resources/js/app.js`.
    pub async fn load(root: impl AsRef<Path>, entry: &str) -> ViteResult<Self> {
        let root = root.as_ref();
        let root = fs::canonicalize(root).await.map_err(|error| {
            manifest_error(format!(
                "cannot open production build {}: {error}",
                root.display()
            ))
        })?;
        let manifest_file = ".vite/manifest.json";
        let json = read_local(&root, manifest_file, MAX_MANIFEST_BYTES)
            .await
            .map_err(|error| manifest_error(format!("cannot read {manifest_file}: {error}")))?;
        let manifest: HashMap<String, ManifestEntry> = serde_json::from_slice(&json)
            .map_err(|error| manifest_error(format!("invalid {manifest_file}: {error}")))?;
        let main = manifest
            .get(entry)
            .ok_or_else(|| manifest_error("JavaScript entry is missing"))?;
        if main.is_entry != Some(true) || media_type(&main.file) != "text/javascript; charset=utf-8"
        {
            return Err(manifest_error("the configured entry must emit JavaScript"));
        }

        let tags = entry_tags(&manifest, entry)?;

        let paths: BTreeSet<_> = manifest
            .values()
            .flat_map(|chunk| {
                std::iter::once(chunk.file.as_str())
                    .chain(chunk.css.iter().flatten().map(String::as_str))
                    .chain(chunk.assets.iter().flatten().map(String::as_str))
            })
            .collect();
        let assets_root = root.join("assets");
        if !fs::symlink_metadata(&assets_root).await?.is_dir() {
            return Err(manifest_error(
                "the production assets/ directory must be a real directory",
            ));
        }
        let mut remaining = MAX_BUILD_BYTES;
        let mut assets = HashMap::new();
        for file in paths {
            let key = asset_key(file)?;
            let bytes = read_local(&assets_root, key, remaining.min(MAX_ASSET_BYTES))
                .await
                .map_err(|error| manifest_error(format!("cannot load {file}: {error}")))?;
            remaining -= bytes.len();
            assets.insert(
                key.to_owned(),
                Asset {
                    bytes,
                    media_type: media_type(key),
                },
            );
        }
        let router = Router::new()
            .route("/build/assets/{*asset}", get(serve_asset))
            .with_state(Arc::new(assets));
        let version = format!("{:x}", Sha256::digest(&json));
        Ok(Self {
            tags,
            version,
            router,
        })
    }

    /// Stable content version of the loaded manifest. This can be used as an
    /// Inertia asset version and updates when Vite changes build fingerprints.
    pub fn version(&self) -> &str {
        &self.version
    }

    /// Render HTML using the request's CSP nonce, supplied by the caller.
    pub fn tags_with_nonce(&self, nonce: &str) -> ViteResult<String> {
        if !valid_attribute_token(nonce) {
            return Err(manifest_error("the CSP nonce is not a base64 token"));
        }
        Ok(self.render_tags(Some(nonce)))
    }

    /// Share the static assets across routers while rendering tags per request.
    pub fn router(&self) -> Router {
        self.router.clone()
    }

    /// Return the HTML head tags and the same-origin `/build/…` asset routes.
    pub fn into_parts(self) -> (String, Router) {
        (self.render_tags(None), self.router)
    }

    fn render_tags(&self, nonce: Option<&str>) -> String {
        let mut html = String::new();
        for tag in &self.tags {
            tag.write(&mut html, nonce);
        }
        html
    }
}

fn valid_attribute_token(value: &str) -> bool {
    let encoded = value.trim_end_matches('=');
    !encoded.is_empty()
        && value.len() - encoded.len() <= 2
        && encoded
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'-' | b'_'))
}

fn integrity(value: &str) -> ViteResult<String> {
    let tokens: Vec<_> = value.split_ascii_whitespace().collect();
    if tokens.is_empty()
        || tokens.iter().any(|token| {
            !token.split_once('-').is_some_and(|(algorithm, digest)| {
                let length = match algorithm {
                    "sha256" => 43,
                    "sha384" => 64,
                    "sha512" => 86,
                    _ => return false,
                };
                digest.trim_end_matches('=').len() == length
                    && (!digest.ends_with('=') || digest.len().is_multiple_of(4))
                    && valid_attribute_token(digest)
            })
        })
    {
        return Err(manifest_error("invalid subresource integrity metadata"));
    }
    Ok(tokens.join(" "))
}

fn entry_tags(manifest: &HashMap<String, ManifestEntry>, entry: &str) -> ViteResult<Vec<AssetTag>> {
    let mut integrity_by_path = HashMap::new();
    for chunk in manifest.values() {
        if let Some(value) = &chunk.integrity {
            let value = integrity(value)?;
            if let Some(existing) = integrity_by_path.insert(chunk.file.as_str(), value.clone()) {
                if existing != value {
                    return Err(manifest_error(
                        "conflicting integrity values for one output file",
                    ));
                }
            }
        }
    }
    let tag = |kind, path: &str| -> ViteResult<AssetTag> {
        Ok(AssetTag {
            kind,
            url: format!("/build/assets/{}", asset_key(path)?),
            integrity: integrity_by_path.get(path).cloned(),
        })
    };
    let main = &manifest[entry].file;
    let mut pending = vec![entry];
    let mut visited = HashSet::new();
    let mut styles = HashSet::new();
    let mut modules = HashSet::from([main.as_str()]);
    let mut tags = Vec::new();
    let mut preloads = Vec::new();
    while let Some(key) = pending.pop() {
        if !visited.insert(key) {
            continue;
        }
        let chunk = manifest
            .get(key)
            .ok_or_else(|| manifest_error("a static import is missing from the manifest"))?;
        for style in chunk.css.iter().flatten().map(String::as_str) {
            if media_type(style) != "text/css; charset=utf-8" {
                return Err(manifest_error("a stylesheet entry does not emit CSS"));
            }
            if styles.insert(style) {
                tags.push(tag(TagKind::Style, style)?);
            }
        }
        if modules.insert(&chunk.file) {
            if media_type(&chunk.file) != "text/javascript; charset=utf-8" {
                return Err(manifest_error("a static import does not emit JavaScript"));
            }
            preloads.push(tag(TagKind::ModulePreload, &chunk.file)?);
        }
        pending.extend(chunk.imports.iter().flatten().rev().map(String::as_str));
    }
    tags.extend(preloads);
    tags.push(tag(TagKind::Script, main)?);
    Ok(tags)
}

fn asset_key(value: &str) -> ViteResult<&str> {
    let parts = value
        .strip_prefix("assets/")
        .ok_or_else(|| manifest_error("an output file is outside assets/"))?;
    for part in parts.split('/') {
        if part.is_empty()
            || matches!(part, "." | "..")
            || !part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        {
            return Err(manifest_error("an output file has an invalid path"));
        }
    }
    Ok(parts)
}

pub(crate) async fn read_local(root: &Path, relative: &str, limit: usize) -> ViteResult<Bytes> {
    let full = fs::canonicalize(root.join(relative)).await?;
    if !full.starts_with(root) || !fs::metadata(&full).await?.is_file() {
        return Err(manifest_error(
            "expected a regular file under the build directory",
        ));
    }
    let mut content = Vec::new();
    fs::File::open(full)
        .await?
        .take((limit + 1) as u64)
        .read_to_end(&mut content)
        .await?;
    if content.len() > limit {
        return Err(manifest_error(
            "the production build exceeds its byte limit",
        ));
    }
    Ok(Bytes::from(content))
}

pub(crate) fn manifest_error(detail: impl Into<String>) -> ViteError {
    ViteError::ManifestError(detail.into())
}

pub(crate) fn media_type(path: &str) -> &'static str {
    match path.rsplit_once('.').map(|(_, ext)| ext) {
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("woff2") => "font/woff2",
        _ => "application/octet-stream",
    }
}

async fn serve_asset(State(files): State<Files>, UrlPath(path): UrlPath<String>) -> Response {
    let Some(asset) = files.get(&path) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    (
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static(asset.media_type),
            ),
            (
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            ),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=0, must-revalidate"),
            ),
        ],
        asset.bytes.clone(),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn production_asset_paths_are_local_url_safe_and_portable() {
        for path in [
            "assets/../private.txt",
            "assets/a//b.js",
            "assets/a\\b.js",
            "assets/a%2fb.js",
            "assets/a\".js",
            "/assets/a.js",
            "https://example.test/a.js",
            "assets/",
        ] {
            assert!(asset_key(path).is_err(), "{path}");
        }
        assert_eq!(
            asset_key("assets/chunks/app-AB_cd01.js").unwrap(),
            "chunks/app-AB_cd01.js"
        );
    }
    #[test]
    fn static_import_styles_are_ordered_and_deduplicated() {
        let manifest: HashMap<String, ManifestEntry> = serde_json::from_str(
            r#"{
            "app": {"file":"assets/app.js", "isEntry":true,
                "css":["assets/app.css","assets/shared.css"], "imports":["shared","other"]},
            "shared": {"file":"assets/shared.js", "css":["assets/shared.css"], "imports":["app"]},
            "other": {"file":"assets/other.js", "css":["assets/other.css"]}
        }"#,
        )
        .unwrap();
        assert_eq!(manifest["app"].is_entry, Some(true));
        assert_eq!(
            entry_tags(&manifest, "app")
                .unwrap()
                .into_iter()
                .map(|tag| tag.url)
                .collect::<Vec<_>>(),
            [
                "/build/assets/app.css",
                "/build/assets/shared.css",
                "/build/assets/other.css",
                "/build/assets/shared.js",
                "/build/assets/other.js",
                "/build/assets/app.js",
            ]
        );
        let mut missing = manifest;
        missing.remove("shared");
        assert!(entry_tags(&missing, "app").is_err());
    }
}
