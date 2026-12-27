//! **EXPERIMENTAL — not part of the RustForge 1.0 supported surface; API may change without a SemVer bump.**
//!
//! # rf-vite - Vite Asset Pipeline Integration
//!
//! Integrates Vite dev server and build tools with RustForge for modern frontend development.
//!
//! ## Features
//!
//! - **Vite Dev Server**: Automatic Vite dev server management
//! - **Hot Module Replacement (HMR)**: Live reload for assets
//! - **Asset Manifest**: Production asset fingerprinting
//! - **Build Integration**: Automatic asset compilation
//!
//! ## HTML and SSR
//!
//! Use [`ViteAssetMode`] at application startup to select the HTML head
//! and corresponding Axum asset routes. The default loads the local
//! production manifest. Use [`ViteDevAssets`] to opt into a loopback Vite
//! origin during development.
//!
//! ```rust,no_run
//! use rf_vite::{ViteAssetMode, ViteDevAssets};
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let mode = ViteAssetMode::default();
//! let (head, routes) = mode.load("public/build", "resources/js/app.js").await?;
//!
//! let local = ViteDevAssets::new("127.0.0.1:3000".parse()?, "127.0.0.1:5173".parse()?)?;
//! let mode = ViteAssetMode::Development(local);
//! let (head, routes) = mode.load("public/build", "resources/js/app.js").await?;
//! # Ok(())
//! # }
//! ```

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use thiserror::Error;
use tokio::fs;
use tokio::process::Command;

mod development;
mod mix;
mod production;

pub use development::{ViteAssetMode, ViteDevAssets};
pub use mix::MixAssets;
pub use production::ProductionAssets;

/// Vite errors
#[derive(Error, Debug)]
pub enum ViteError {
    #[error("Vite not found: {0}")]
    NotFound(String),

    #[error("Dev server error: {0}")]
    DevServerError(String),

    #[error("Build error: {0}")]
    BuildError(String),

    #[error("Manifest error: {0}")]
    ManifestError(String),

    #[error("IO error: {0}")]
    IoError(#[from] std::io::Error),

    #[error("JSON error: {0}")]
    JsonError(#[from] serde_json::Error),
}

pub type ViteResult<T> = Result<T, ViteError>;

/// Vite configuration
#[derive(Debug, Clone)]
pub struct ViteConfig {
    /// Project root directory
    root: PathBuf,

    /// Entry points
    entries: Vec<String>,

    /// Dev server port
    port: u16,

    /// Dev server host
    host: String,

    /// Build output directory
    build_dir: PathBuf,

    /// Manifest file name
    manifest: String,
}

impl ViteConfig {
    /// Create a new Vite configuration
    pub fn new<P: AsRef<Path>>(root: P) -> Self {
        Self {
            root: root.as_ref().to_path_buf(),
            entries: Vec::new(),
            port: 5173,
            host: "localhost".to_string(),
            build_dir: PathBuf::from("public/build"),
            manifest: "manifest.json".to_string(),
        }
    }

    /// Add an entry point
    pub fn entry(mut self, entry: impl Into<String>) -> Self {
        self.entries.push(entry.into());
        self
    }

    /// Set dev server port
    pub fn port(mut self, port: u16) -> Self {
        self.port = port;
        self
    }

    /// Set dev server host
    pub fn host(mut self, host: impl Into<String>) -> Self {
        self.host = host.into();
        self
    }

    /// Set build output directory
    pub fn build_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.build_dir = dir.into();
        self
    }

    /// Start Vite dev server
    pub async fn dev_server(self) -> ViteResult<ViteDevServer> {
        ViteDevServer::start(self).await
    }

    /// Build assets for production
    pub async fn build(self) -> ViteResult<ViteManifest> {
        ViteBuild::run(self).await
    }
}

/// Vite dev server
pub struct ViteDevServer {
    config: ViteConfig,
    process: Option<tokio::process::Child>,
}

impl ViteDevServer {
    /// Start the dev server
    pub async fn start(mut config: ViteConfig) -> ViteResult<Self> {
        let address = development::legacy_address(&config.host, config.port)?;
        let vite = Path::new("node_modules/vite/bin/vite.js");
        if !fs::metadata(config.root.join(vite))
            .await
            .is_ok_and(|metadata| metadata.is_file())
        {
            return Err(ViteError::NotFound(
                "install Vite in the project's node_modules before starting development".into(),
            ));
        }

        let child = Command::new("node")
            .arg(vite)
            .args([
                "--host",
                &address.ip().to_string(),
                "--port",
                &address.port().to_string(),
                "--strictPort",
            ])
            .current_dir(&config.root)
            .kill_on_drop(true)
            .spawn()?;

        config.host = address.ip().to_string();
        Ok(Self {
            config,
            process: Some(child),
        })
    }

    /// Get dev server URL
    pub fn url(&self) -> String {
        if self.config.host.eq_ignore_ascii_case("localhost") {
            return format!("http://localhost:{}", self.config.port);
        }
        let host = &self.config.host;
        if let Ok(address) = host.parse::<std::net::Ipv6Addr>() {
            return format!("http://[{address}]:{}", self.config.port);
        }
        format!("http://{host}:{}", self.config.port)
    }

    /// Generate script tag for dev server
    pub fn script(&self, entry: &str) -> ViteResult<String> {
        development::legacy_address(&self.config.host, self.config.port)?;
        development::script(&self.url(), entry)
    }

    /// Generate link tag for CSS
    pub fn link(&self, entry: &str) -> ViteResult<String> {
        development::legacy_address(&self.config.host, self.config.port)?;
        development::link(&self.url(), entry)
    }

    /// Stop the dev server
    pub async fn stop(&mut self) -> ViteResult<()> {
        if let Some(mut child) = self.process.take() {
            child.kill().await?;
        }
        Ok(())
    }
}

impl Drop for ViteDevServer {
    fn drop(&mut self) {
        if let Some(mut child) = self.process.take() {
            // Try to kill the process
            let _ = child.start_kill();
        }
    }
}

/// Vite build manager
struct ViteBuild;

impl ViteBuild {
    /// Run Vite build
    async fn run(config: ViteConfig) -> ViteResult<ViteManifest> {
        // Check if Vite is available
        let vite_check = Command::new("npx")
            .args(["vite", "--version"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;

        if vite_check.is_err() || !vite_check?.success() {
            return Err(ViteError::NotFound(
                "Vite not found. Install with: npm install -D vite".to_string(),
            ));
        }

        // Run build
        let output = Command::new("npx")
            .args(["vite", "build"])
            .current_dir(&config.root)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(ViteError::BuildError(stderr.to_string()));
        }

        // Load manifest
        let manifest_path = config.root.join(&config.build_dir).join(&config.manifest);
        ViteManifest::load(manifest_path, config.build_dir).await
    }
}

/// Vite manifest (for production)
#[derive(Debug, Clone)]
pub struct ViteManifest {
    entries: HashMap<String, ManifestEntry>,
    build_dir: PathBuf,
    public_base: Option<String>,
}

impl ViteManifest {
    /// Load manifest from file
    pub async fn load<P: AsRef<Path>>(path: P, build_dir: PathBuf) -> ViteResult<Self> {
        let content = fs::read_to_string(path).await?;
        let entries: HashMap<String, ManifestEntry> = serde_json::from_str(&content)?;

        Ok(Self {
            entries,
            build_dir,
            public_base: None,
        })
    }

    /// Set the unescaped, origin-relative URL prefix, for example `/build`.
    ///
    /// Set this for an absolute build directory or when its public mount
    /// differs from the relative build directory.
    pub fn with_public_base(mut self, base: &str) -> ViteResult<Self> {
        let path = base.strip_prefix('/').ok_or_else(|| {
            ViteError::ManifestError("The public base must start with '/'".into())
        })?;
        self.public_base = Some(encode_relative_url_path(path)?);
        Ok(self)
    }

    /// Get entry by name
    pub fn get(&self, entry: &str) -> Option<&ManifestEntry> {
        self.entries.get(entry)
    }

    /// Generate script tag for production
    pub fn script(&self, entry: &str) -> ViteResult<String> {
        let manifest_entry = self
            .entries
            .get(entry)
            .ok_or_else(|| ViteError::ManifestError(format!("Entry not found: {}", entry)))?;

        let build_path = self.asset_url(&manifest_entry.file)?;

        let mut tags = format!(r#"<script type="module" src="{}"></script>"#, build_path);

        // Include CSS files
        if let Some(css) = &manifest_entry.css {
            for css_file in css {
                let css_path = self.asset_url(css_file)?;
                tags.push_str(&format!(r#"<link rel="stylesheet" href="{}">"#, css_path));
            }
        }

        Ok(tags)
    }

    /// Generate link tag for CSS
    pub fn link(&self, entry: &str) -> ViteResult<String> {
        let manifest_entry = self
            .entries
            .get(entry)
            .ok_or_else(|| ViteError::ManifestError(format!("Entry not found: {}", entry)))?;

        let build_path = self.asset_url(&manifest_entry.file)?;
        Ok(format!(r#"<link rel="stylesheet" href="{}">"#, build_path))
    }

    fn asset_url(&self, filename: &str) -> ViteResult<String> {
        let relative = encode_relative_url_path(filename)?;
        if relative.is_empty() {
            return Err(ViteError::ManifestError("The asset path is empty".into()));
        }

        let base = if let Some(base) = &self.public_base {
            std::borrow::Cow::Borrowed(base.as_str())
        } else {
            let error = || {
                ViteError::ManifestError(
                    "Set with_public_base for a build directory without a relative URL path".into(),
                )
            };
            let directory = self.build_dir.to_str().ok_or_else(error)?;
            std::borrow::Cow::Owned(encode_relative_url_path(directory).map_err(|_| error())?)
        };
        if base.is_empty() {
            Ok(format!("/{relative}"))
        } else {
            Ok(format!("/{base}/{relative}"))
        }
    }
}

fn encode_relative_url_path(path: &str) -> ViteResult<String> {
    if path.starts_with(['/', '\\'])
        || matches!(path.as_bytes(), [drive, b':', ..] if drive.is_ascii_alphabetic())
    {
        return Err(ViteError::ManifestError(
            "Expected a relative URL path".into(),
        ));
    }

    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut url = String::with_capacity(path.len());
    for component in path.split(['/', '\\']) {
        match component {
            "" | "." => continue,
            ".." => return Err(ViteError::ManifestError("Parent URL path component".into())),
            _ => {}
        }
        if !url.is_empty() {
            url.push('/');
        }
        for byte in component.bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                url.push(char::from(byte));
            } else {
                url.push('%');
                url.push(char::from(HEX[usize::from(byte >> 4)]));
                url.push(char::from(HEX[usize::from(byte & 15)]));
            }
        }
    }
    Ok(url)
}

/// Manifest entry
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestEntry {
    /// Output file name
    pub file: String,

    /// Source file name
    #[serde(skip_serializing_if = "Option::is_none")]
    pub src: Option<String>,

    /// Is entry point
    #[serde(alias = "isEntry", skip_serializing_if = "Option::is_none")]
    pub is_entry: Option<bool>,

    /// CSS files
    #[serde(skip_serializing_if = "Option::is_none")]
    pub css: Option<Vec<String>>,

    /// Assets
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assets: Option<Vec<String>>,

    /// Browser-enforced Subresource Integrity metadata from the build.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub integrity: Option<String>,

    /// Imports
    #[serde(skip_serializing_if = "Option::is_none")]
    pub imports: Option<Vec<String>>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const JS_ENTRY: &str = "resources/js/app.js";
    const CSS_ENTRY: &str = "resources/css/app.css";

    struct ManifestFixture(PathBuf);

    impl ManifestFixture {
        async fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let directory = std::env::temp_dir().join(format!(
                "RustForge Vite Zürich {} {}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&directory).await.unwrap();
            let fixture = Self(directory);
            fs::write(
                fixture.0.join("manifest.json"),
                r#"{
                    "resources/js/app.js": {
                        "file": "assets/app-abc123.js",
                        "isEntry": true,
                        "css": ["assets/app-xyz789.css"]
                    },
                    "resources/css/app.css": {
                        "file": "assets/with space/Zürich & base.css"
                    }
                }"#,
            )
            .await
            .unwrap();
            fixture
        }

        async fn load(&self, build_dir: &str) -> ViteManifest {
            ViteManifest::load(self.0.join("manifest.json"), PathBuf::from(build_dir))
                .await
                .unwrap()
        }
    }

    impl Drop for ManifestFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn test_vite_config_builder() {
        let config = ViteConfig::new("./")
            .entry("resources/js/app.js")
            .entry("resources/css/app.css")
            .port(3000)
            .host("0.0.0.0");

        assert_eq!(config.entries.len(), 2);
        assert_eq!(config.port, 3000);
        assert_eq!(config.host, "0.0.0.0");
    }

    #[test]
    fn test_dev_server_url() {
        let config = ViteConfig::new("./").port(5173).host("localhost");
        let server = ViteDevServer {
            config,
            process: None,
        };

        assert_eq!(server.url(), "http://localhost:5173");
    }

    #[test]
    fn test_dev_server_script_tag() {
        let config = ViteConfig::new("./");
        let server = ViteDevServer {
            config,
            process: None,
        };

        let tag = server.script("resources/js/app.js").unwrap();

        assert!(tag.contains("@vite/client"));
        assert!(tag.contains("resources/js/app.js"));
    }

    #[tokio::test]
    async fn test_manifest_parsing() {
        let fixture = ManifestFixture::new().await;
        let manifest = fixture.load("public/build").await;
        let entry = manifest.get(JS_ENTRY).unwrap();
        assert_eq!(entry.file, "assets/app-abc123.js");
        assert_eq!(entry.css.as_ref().unwrap()[0], "assets/app-xyz789.css");
    }

    #[tokio::test]
    async fn relative_windows_and_posix_build_dirs_generate_the_same_urls() {
        let fixture = ManifestFixture::new().await;
        for directory in ["public/build", r"public\build", r".\public\build\"] {
            let manifest = fixture.load(directory).await;
            assert_eq!(
                manifest.script(JS_ENTRY).unwrap(),
                concat!(
                    r#"<script type="module" src="/public/build/assets/app-abc123.js"></script>"#,
                    r#"<link rel="stylesheet" href="/public/build/assets/app-xyz789.css">"#
                )
            );
            assert_eq!(
                manifest.link(CSS_ENTRY).unwrap(),
                r#"<link rel="stylesheet" href="/public/build/assets/with%20space/Z%C3%BCrich%20%26%20base.css">"#
            );
        }
    }

    #[tokio::test]
    async fn absolute_filesystem_paths_use_an_explicit_public_base() {
        let fixture = ManifestFixture::new().await;
        for directory in [
            "/srv/RustForge Zürich/build",
            r"C:\app\RustForge Zürich\build",
            r"\\server\share\RustForge Zürich\build",
            r"C:build",
        ] {
            let manifest = fixture.load(directory).await;
            assert!(manifest.get(JS_ENTRY).is_some());
            assert!(manifest.script(JS_ENTRY).is_err(), "{directory}");
            assert!(manifest.link(CSS_ENTRY).is_err(), "{directory}");
            let manifest = manifest.with_public_base("/build").unwrap();
            assert_eq!(
                manifest.script(JS_ENTRY).unwrap(),
                concat!(
                    r#"<script type="module" src="/build/assets/app-abc123.js"></script>"#,
                    r#"<link rel="stylesheet" href="/build/assets/app-xyz789.css">"#
                )
            );
            assert_eq!(
                manifest.link(CSS_ENTRY).unwrap(),
                r#"<link rel="stylesheet" href="/build/assets/with%20space/Z%C3%BCrich%20%26%20base.css">"#
            );
        }
    }

    #[tokio::test]
    async fn public_base_stays_on_the_application_origin() {
        let fixture = ManifestFixture::new().await;
        let manifest = fixture.load("public/build").await;
        assert!(manifest
            .clone()
            .with_public_base("//elsewhere.test")
            .is_err());
        assert!(manifest
            .clone()
            .with_public_base("/static/../private")
            .is_err());
        assert_eq!(
            manifest
                .with_public_base("/")
                .unwrap()
                .link(CSS_ENTRY)
                .unwrap(),
            r#"<link rel="stylesheet" href="/assets/with%20space/Z%C3%BCrich%20%26%20base.css">"#
        );
    }

    #[test]
    fn test_config_defaults() {
        let config = ViteConfig::new("./");

        assert_eq!(config.port, 5173);
        assert_eq!(config.host, "localhost");
        assert_eq!(config.build_dir, PathBuf::from("public/build"));
        assert_eq!(config.manifest, "manifest.json");
    }
}
