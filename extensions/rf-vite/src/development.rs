//! Explicit HTML asset selection for local development.

use crate::{encode_relative_url_path, ProductionAssets, ViteError, ViteResult};
use axum::Router;
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::Path,
};

/// An explicitly configured Vite origin for a loopback-only development app.
#[derive(Clone, Copy, Debug)]
pub struct ViteDevAssets {
    vite_address: SocketAddr,
}

impl ViteDevAssets {
    /// Both addresses must have nonzero ports and literal loopback IPs.
    ///
    /// Pass the bound backend address (for example, `listener.local_addr()`).
    /// Start Vite separately and configure CORS for the backend's exact origin.
    pub fn new(app_address: SocketAddr, vite_address: SocketAddr) -> ViteResult<Self> {
        check_loopback(app_address)?;
        check_loopback(vite_address)?;
        Ok(Self { vite_address })
    }

    /// The Vite origin as used by the browser's module requests.
    pub fn origin(&self) -> String {
        format!("http://{}", self.vite_address)
    }

    /// Render the HMR client followed by one JavaScript or TypeScript entry.
    pub fn script(&self, entry: &str) -> ViteResult<String> {
        script(&self.origin(), entry)
    }

    /// Render a direct stylesheet entry. Prefer importing CSS from the module.
    pub fn link(&self, entry: &str) -> ViteResult<String> {
        link(&self.origin(), entry)
    }
}

/// Choose the HTML head and Axum asset routes at application startup.
#[derive(Clone, Copy, Debug, Default)]
pub enum ViteAssetMode {
    /// Use the local Vite production manifest and serve its built assets.
    #[default]
    Production,
    /// Emit browser URLs for a Vite server started on loopback.
    Development(ViteDevAssets),
}

impl ViteAssetMode {
    /// Return the head markup and the router to merge into the application.
    ///
    /// Development mode emits only tags. Vite serves the files from its own
    /// loopback origin. Production mode never reads a hot file or a dev origin.
    pub async fn load(
        self,
        build_dir: impl AsRef<Path>,
        entry: &str,
    ) -> ViteResult<(String, Router)> {
        match self {
            Self::Production => Ok(ProductionAssets::load(build_dir, entry).await?.into_parts()),
            Self::Development(dev) => Ok((dev.script(entry)?, Router::new())),
        }
    }
}

fn check_loopback(address: SocketAddr) -> ViteResult<()> {
    if !address.ip().is_loopback()
        || address.port() == 0
        || matches!(address, SocketAddr::V6(address) if address.scope_id() != 0)
    {
        return Err(ViteError::DevServerError(
            "local development requires a loopback IP and a nonzero port".into(),
        ));
    }
    Ok(())
}

pub(crate) fn legacy_address(host: &str, port: u16) -> ViteResult<SocketAddr> {
    let ip = if host.eq_ignore_ascii_case("localhost") {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    } else {
        let host = host
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .unwrap_or(host);
        host.parse::<IpAddr>().map_err(|_| {
            ViteError::DevServerError(
                "the development host must be a loopback IP or localhost".into(),
            )
        })?
    };
    let address = SocketAddr::new(ip, port);
    check_loopback(address)?;
    Ok(address)
}

pub(crate) fn script(origin: &str, entry: &str) -> ViteResult<String> {
    let entry = entry_path(entry, &["js", "mjs", "jsx", "ts", "mts", "tsx"])?;
    Ok(format!(
        concat!(
            r#"<script type="module" src="{origin}/@vite/client"></script>"#,
            "\n",
            r#"<script type="module" src="{origin}/{entry}"></script>"#,
        ),
        origin = origin,
        entry = entry,
    ))
}

pub(crate) fn link(origin: &str, entry: &str) -> ViteResult<String> {
    let entry = entry_path(entry, &["css"])?;
    Ok(format!(
        r#"<link rel="stylesheet" href="{origin}/{entry}">"#
    ))
}

fn entry_path(entry: &str, extensions: &[&str]) -> ViteResult<String> {
    let invalid = || {
        ViteError::DevServerError(
            "expected a relative project entry path with a supported extension".into(),
        )
    };
    if entry
        .chars()
        .any(|c| c.is_control() || matches!(c, ':' | '?' | '#' | '%' | '@'))
        || entry.split(['/', '\\']).any(|part| {
            part.is_empty() || part.starts_with('.') || part.eq_ignore_ascii_case("node_modules")
        })
        || !entry
            .rsplit_once('.')
            .is_some_and(|(_, ext)| extensions.contains(&ext))
    {
        return Err(invalid());
    }
    encode_relative_url_path(entry).map_err(|_| invalid())
}
