//! Service provider pattern for RustForge
//!
//! This crate implements Laravel-style service providers for RustForge applications.
//! Service providers are the central place to configure your application's services.
//!
//! # Quick Start
//!
//! ```rust
//! use rf_providers::{ServiceProvider, Application};
//! use async_trait::async_trait;
//!
//! struct MyServiceProvider;
//!
//! #[async_trait]
//! impl ServiceProvider for MyServiceProvider {
//!     async fn register(&self, app: &mut Application) -> anyhow::Result<()> {
//!         // Register bindings
//!         app.bind("database", || {
//!             Box::new("Database connection") as Box<dyn std::any::Any + Send + Sync>
//!         }).await;
//!         Ok(())
//!     }
//!
//!     async fn boot(&self, app: &Application) -> anyhow::Result<()> {
//!         // Boot services
//!         Ok(())
//!     }
//! }
//! ```

mod application;
mod provider;

pub use anyhow::{Error, Result};
pub use application::{Application, BoxedService, Container, Injectable, Lifetime};
pub use async_trait::async_trait;
pub use provider::{DeferredProvider, ServiceProvider};

/// Add package providers selected by `forge package:discover` to an application.
///
/// The registry is a compile-time input in the calling package. The providers
/// implement [`Default`] and [`ServiceProvider`]. Call [`Application::boot`]
/// as usual or pass the result to `rf::Application::with_providers`.
#[macro_export]
macro_rules! discover_packages {
    ($app:expr $(,)?) => {{
        let install: fn($crate::Application) -> $crate::Application = include!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/bootstrap/cache/providers.rs"
        ));
        install($app)
    }};
}
