//! # rf-view: Laravel Blade-like Template System for Rust
//!
//! A Tera-based template engine with Laravel Blade-inspired API for RustForge.
//!
//! ## Features
//!
//! - **Blade-like Syntax**: Familiar template syntax for Laravel developers
//! - **Layouts & Extends**: Template inheritance with layouts
//! - **Components**: Reusable template components
//! - **Custom Filters**: Register custom Tera filters
//! - **Axum Integration**: First-class support for Axum responses
//!
//! ## File-based pages
//!
//! [`Folio`] discovers Tera pages at startup and creates a router for Axum.
//! [`Head`] builds isolated document metadata from site defaults, page
//! overrides and request-local metadata. A layout can include the rendered
//! fragment with `{{ head_html | safe }}`.
//!
//! ```no_run
//! use axum::Router;
//! use rf_view::{Folio, Head};
//!
//! fn routes() -> Result<Router, rf_view::FolioError> {
//!     let pages = Folio::load("templates/pages")?
//!         .with_defaults(Head::new().description("RustForge pages"));
//!     Ok(Router::new().nest("/site", pages.into_router()))
//! }
//! ```
//!
//! ## Quick Start
//!
//! ```rust,no_run
//! use rf_view::{View, ViewEngine};
//! use serde_json::json;
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! // Initialize the view engine
//! ViewEngine::init("templates/**/*")?;
//!
//! // Render a view
//! let html = View::make("welcome", json!({
//!     "title": "Welcome",
//!     "user": "John Doe"
//! })).render().await?;
//!
//! // With layout
//! let html = View::make("pages.home", json!({"title": "Home"}))
//!     .layout("layouts.app")
//!     .render()
//!     .await?;
//! # Ok(())
//! # }
//! ```
//!
//! ## Template Example
//!
//! ```html
//! {{!-- layouts/app.tera --}}
//! <!DOCTYPE html>
//! <html>
//! <head>
//!     <title>{% block title %}{{ title }}{% endblock %}</title>
//! </head>
//! <body>
//!     {% block content %}{% endblock %}
//! </body>
//! </html>
//!
//! {{!-- pages/home.tera --}}
//! {% extends "layouts/app.tera" %}
//!
//! {% block title %}Home - {{ super() }}{% endblock %}
//!
//! {% block content %}
//! <h1>Welcome, {{ user }}!</h1>
//! {% endblock %}
//! ```

pub mod engine;
pub mod error;
pub mod facade;
pub mod folio;
pub mod head;
pub mod reactive;
pub mod response;
mod tera_builtins;
pub mod view;

pub use engine::ViewEngine;
pub use error::{ViewError, ViewResult};
pub use facade::{ViewFacade, ViewFacadeResponse, GLOBAL_VIEW_ENGINE};
pub use folio::{Folio, FolioError, FolioRoutes, PageData, PageRequest};
pub use head::{Head, HeadError, HeadLink};
pub use response::ViewResponse;
pub mod template_builtins;
pub use tera_builtins::{register_template_builtins, template_engine};
pub use view::View;

pub use tera::{Context, Value};

/// The upstream Tera 1 type. RF engines already register the compatibility
/// built-ins. For a Tera instance you construct, call [`template_builtins::register`].
pub use tera::Tera;
