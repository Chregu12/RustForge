//! File storage system for RustForge
//!
//! Provides a unified storage interface with multiple backend support.
//!
//! # Features
//!
//! - Storage trait for backend abstraction
//! - Local filesystem storage
//! - SFTP v3 over mutually authenticated pure ML-KEM TLS with the `sftp` feature
//! - In-memory storage for testing
//! - Async file operations
//! - S3 storage and presigned URLs with the default `s3` feature
//! - `FileService` for the StoragePort contract with the `plugins` feature
//!
//! Disable default features to build the local and in-memory backends and
//! their synchronous bridges without the AWS SDK.
//!
//! # Quick Start
//!
//! ```
//! use rf_storage::{MemoryStorage, Storage};
//!
//! # async fn example() -> Result<(), Box<dyn std::error::Error>> {
//! let storage = MemoryStorage::new();
//!
//! // Store file
//! storage.put("test.txt", b"Hello, World!".to_vec()).await?;
//!
//! // Check existence
//! assert!(storage.exists("test.txt").await?);
//!
//! // Get file
//! let contents = storage.get("test.txt").await?;
//! assert_eq!(contents, b"Hello, World!");
//! # Ok(())
//! # }
//! ```

pub mod bridge;
mod error;
pub mod facade;
mod fake;
mod local;
mod local_path;
mod local_upload;
mod manager;
mod memory;
mod read_through;
#[cfg(feature = "s3")]
mod s3;
mod scoped;
/// FileService wrapper over the rf-plugins StoragePort contract.
/// Only available when the `"plugins"` feature is enabled.
#[cfg(feature = "plugins")]
pub mod service;
#[cfg(feature = "sftp")]
mod sftp;
mod storage;
pub mod storage_manager;
mod stream;

pub use bridge::{AsyncBridge, BridgedStorage};
pub use error::{StorageError, StorageResult};
pub use facade::StorageFacade;
pub use fake::StorageFake;
pub use local::LocalStorage;
pub use manager::StorageManager;
pub use memory::MemoryStorage;
pub use read_through::ReadThroughStorage;
#[cfg(feature = "s3")]
pub use s3::{S3Config, S3Storage};
pub use scoped::ScopedStorage;
#[cfg(feature = "sftp")]
pub use sftp::{SftpConfig, SftpStorage};
pub use storage::{Storage, TemporaryUpload};
pub use storage_manager::{StorageDisk, StorageManagerFacade, GLOBAL_STORAGE};
pub use stream::{detect_content_type, extract_file_name, FileStream};

/// Prelude module for convenient imports
pub mod prelude {
    pub use crate::{
        detect_content_type, extract_file_name, AsyncBridge, BridgedStorage, FileStream,
        LocalStorage, MemoryStorage, Storage, StorageError, StorageManager, StorageResult,
    };
    #[cfg(feature = "s3")]
    pub use crate::{S3Config, S3Storage};
    #[cfg(feature = "sftp")]
    pub use crate::{SftpConfig, SftpStorage};
}
