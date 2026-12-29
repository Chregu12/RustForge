//! # rf-storage Prelude
//!
//! Local and in-memory drivers are always available. Enable the default
//! `s3` feature to include `S3Config` and `S3Storage`.
//!
//! ## Usage
//!
//! ```rust
//! use rf_storage::prelude::*;
//! ```

// Re-export commonly used items
pub use crate::error::{StorageError, StorageResult};
pub use crate::local::LocalStorage;
pub use crate::manager::StorageManager;
pub use crate::memory::MemoryStorage;
#[cfg(feature = "s3")]
pub use crate::s3::{S3Config, S3Storage};
pub use crate::storage::Storage;
pub use crate::stream::{detect_content_type, extract_file_name, FileStream};
