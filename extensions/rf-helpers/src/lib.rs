//! # RustForge Helpers
//!
//! Laravel-style global helper functions for maximum developer productivity.
//!
//! ## Modules
//! - `arr` - Array/Vec helper functions
//! - `str` - String manipulation helpers
//! - `url` - URL generation helpers
//! - `path` - Path helpers (storage_path, public_path, etc.)
//! - `number` - Locale-aware number presentation and parsing
//!
//! ## Usage
//!
//! ```rust,no_run
//! use rf_helpers::*;
//!
//! // String helpers
//! let slug = str::slug("Hello World"); // "hello-world"
//! let plural = str::plural("user"); // "users"
//!
//! // Array helpers
//! let items = vec![1, 2, 3, 4, 5];
//! let first = arr::first(&items, |&x| x > 2); // Some(&3)
//!
//! // Debug helpers
//! let some_value = "debug me";
//! let another_value = 42;
//! dd!(some_value); // Dump and die
//! dump!(another_value); // Dump without dying
//! ```

mod support;
pub use support::{
    class_uses_recursive, cookie, fake, faker, literal, report, trait_uses_recursive, value,
    Cookie, InvalidCookie, TraitList, UsesTraits,
};
pub mod arr;
pub mod misc;
pub use arr as Arr;
pub use misc::{
    blank, filled, optional, rescue, retry, tap, throw_if, throw_unless, transform, when, with,
};
pub mod number;
pub mod path;
pub use number::{Number, NumberError};
pub mod str;
pub use str as Str;
mod uri;
pub mod url;
pub use uri::{uri, Uri, UriError};

// Re-export commonly used functions
pub use arr::*;
pub use path::*;
pub use str::*;
pub use url::*;

// `arr` and `str` both define `random` and `contains`. Surface the string
// variants at the crate root (the common Laravel `Str::random` / `Str::contains`
// helpers); the array variants remain available as `arr::random` / `arr::contains`.
// The explicit re-exports shadow the globs above and resolve the otherwise
// ambiguous-glob-reexport warnings.
pub use arr::{take, wrap};
pub use str::{contains, random};
pub use url::is_url;

/// Start a fluent string transformation.
pub fn str(value: impl Into<String>) -> Stringable {
    Str::of(value)
}

// Macros
/// Dump and die - prints debug output and exits the process
#[macro_export]
macro_rules! dd {
    ($($arg:tt)*) => {{
        eprintln!("🔍 Debug Dump ({}:{})", file!(), line!());
        eprintln!("{:#?}", $($arg)*);
        eprintln!("💀 Process terminated by dd!");
        std::process::exit(1);
    }};
}

/// Dump - prints debug output without exiting
#[macro_export]
macro_rules! dump {
    ($($arg:tt)*) => {{
        eprintln!("🔍 Debug Dump ({}:{})", file!(), line!());
        eprintln!("{:#?}", $($arg)*);
    }};
}

// Misc helpers
pub use env_var as env;
use std::process;

/// Get environment variable value
pub fn env_var(key: &str) -> Option<String> {
    std::env::var(key).ok()
}

/// Get environment variable with default value
pub fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

/// Abort with HTTP status code
pub fn abort(code: u16) -> axum::http::Response<axum::body::Body> {
    let mut response = axum::http::Response::new(axum::body::Body::empty());
    *response.status_mut() = axum::http::StatusCode::from_u16(code)
        .unwrap_or(axum::http::StatusCode::INTERNAL_SERVER_ERROR);
    response
}

/// Abort if condition is true
pub fn abort_if(condition: bool, code: u16) -> Option<axum::http::Response<axum::body::Body>> {
    if condition {
        Some(abort(code))
    } else {
        None
    }
}

/// Abort unless condition is true
pub fn abort_unless(condition: bool, code: u16) -> Option<axum::http::Response<axum::body::Body>> {
    abort_if(!condition, code)
}

/// Exit the process with a status code
pub fn exit(code: i32) -> ! {
    process::exit(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_env_or() {
        if let Some(path) = env("PATH") {
            assert_eq!(env_or("PATH", "default"), path);
        }
        assert_eq!(env_or("", "default"), "default");
    }

    #[test]
    fn test_abort_if() {
        assert!(abort_if(true, 404).is_some());
        assert!(abort_if(false, 404).is_none());
    }

    #[test]
    fn test_abort_unless() {
        assert!(abort_unless(false, 404).is_some());
        assert!(abort_unless(true, 404).is_none());
    }
}
