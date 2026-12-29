//! # rf-request
//!
//! Request handling and implicit (task-local) request globals for RustForge.
//!
//! ## Implicit request globals (`capture_request` pattern)
//!
//! Add the `capture_request` middleware once at the router level; your handlers
//! can then call the global helpers without threading a `Request` argument:
//!
//! ```rust,ignore
//! use rf_request::{input, has, all, file};
//!
//! // Inside a handler wired to a router that has capture_request as a layer:
//! async fn store() -> impl axum::response::IntoResponse {
//!     // Deserialize a JSON/form/query field.  Returns None outside a request scope
//!     // or if the field is absent / cannot coerce to the requested type.
//!     let title: Option<String> = input("title");
//!     let page:  Option<usize>  = input("page");   // coerces "2" -> 2
//!
//!     // Check presence without consuming the value.
//!     if !has("title") { /* ... */ }
//!
//!     // All merged fields as a HashMap<String, serde_json::Value>.
//!     let fields = all();
//!
//!     // An uploaded file from a multipart field named "avatar".
//!     if let Some(upload) = file("avatar") {
//!         let _ = upload.content_type();  // e.g. "image/png"
//!     }
//! }
//! ```
//!
//! These functions return empty / `None` when called outside a
//! `capture_request` scope (e.g. in unit tests without the middleware).
//!
//! ## `capture_request` middleware
//!
//! ```rust,ignore
//! use rf_request::capture_request;
//! use axum::middleware::from_fn;
//!
//! let app = router.layer(from_fn(capture_request));
//! ```
//!
//! ## Precognition and multipart submissions
//!
//! Apply authentication, authorization and CSRF outside the Precognition
//! layer. Preview requests carry JSON form fields. The write handler can
//! extract this crate's `Request` on the same route to receive multipart fields
//! and file bytes on submission. Check required files and validate their bytes
//! before calling [`UploadedFile::store_as`] with a server-generated name in a
//! trusted directory. The declared MIME type is client-provided metadata.
//! Both storage methods return `AlreadyExists` if the destination is occupied.
//! See [Laravel 13 Precognition uploads](https://laravel.com/docs/13.x/precognition#handling-file-uploads)
//! and [Laravel 13 file validation](https://laravel.com/docs/13.x/validation#validating-files).
//!
//! JSON, form-encoded and multipart parsing use the Axum body limit (2 MiB by
//! default), with a hard ceiling of 10 MiB. Install `DefaultBodyLimit::max`
//! outside whichever layer first parses the body, including [`capture_request`]
//! when installed, to allow a larger request or enforce a smaller limit.
//! The limit counts multipart headers and any bytes after the ending boundary.

pub mod context;
pub mod error;
pub mod extractors;
pub mod request;
pub mod session;
pub mod upload;
pub mod user;

// Re-export main types
pub use context::{
    all, capture_path_params, capture_request, file, has, input, request, with_request_context,
    RequestContext,
};
pub use error::{RequestError, RequestResult};
pub use extractors::RequestExtractor;
pub use request::Request;
pub use session::Session;
pub use upload::UploadedFile;
pub use user::User;

/// Prelude module for convenient imports
pub mod prelude {
    pub use crate::{
        error::{RequestError, RequestResult},
        extractors::RequestExtractor,
        request::Request,
        session::Session,
        user::User,
    };
}
