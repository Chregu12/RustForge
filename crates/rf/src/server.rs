//! HTTP entry points for the global route registry.
use std::io;

use axum::Router;
use tokio::net::{TcpListener, ToSocketAddrs};

/// Build the registered routes with request input, files, paths and page metadata.
/// Use this for in-process tests or to add your own axum layers before serving.
pub fn app() -> Router {
    crate::global_router()
        .build_router()
        .layer(axum::middleware::from_fn(rf_request::capture_request))
        .layer(axum::middleware::from_fn(crate::head::capture_head))
}

/// Serve with the same TLS and shutdown configuration as [`crate::Application`].
/// A listener outside loopback requires configured HTTPS credentials.
pub async fn serve(listener: TcpListener, router: Router) -> io::Result<()> {
    let tls = rf_tls::Https::from_env()?;
    if !listener.local_addr()?.ip().is_loopback() && tls.is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Binding outside loopback requires RF_TLS_CERT_FILE and RF_TLS_KEY_FILE",
        ));
    }
    crate::Application::from_router(router)
        .serve_configured(listener, tls)
        .await
}

/// Start the registered routes from a regular `fn main()`.
///
/// This owns a multi-thread Tokio runtime. In an existing async application
/// use [`serve`] with a bound listener and [`app`] instead.
///
/// ```no_run
/// use rf::prelude::*;
/// fn main() -> std::io::Result<()> {
///     get("/", || async { json("Hello") });
///     rf::run("127.0.0.1:3000")
/// }
/// ```
pub fn run(address: impl ToSocketAddrs) -> io::Result<()> {
    if tokio::runtime::Handle::try_current().is_ok() {
        return Err(io::Error::other(
            "rf::run owns its runtime. Use rf::serve(listener, rf::app()).await inside Tokio",
        ));
    }
    tokio::runtime::Runtime::new()?.block_on(async {
        let listener = TcpListener::bind(address).await?;
        serve(listener, app()).await
    })
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn run_reports_nested_runtime_without_panicking() {
        let error = super::run("127.0.0.1:0").unwrap_err();
        assert!(error.to_string().contains("rf::serve"));
    }
}
