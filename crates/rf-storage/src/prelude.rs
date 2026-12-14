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

pub use crate::{
    detect_content_type, extract_file_name, AsyncBridge, BridgedStorage, FileStream, LocalStorage,
    MemoryStorage, Storage, StorageDisk, StorageError, StorageManager, StorageResult,
};
#[cfg(feature = "s3")]
pub use crate::{S3Config, S3Storage};
