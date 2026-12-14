//! File storage system for RustForge
//!
//! Provides a unified storage interface with multiple backend support.
//!
//! # Features
//!
//! - Storage trait for backend abstraction
//! - Local filesystem storage
//! - In-memory storage for testing
//! - Async file operations
//! - S3-compatible storage via the default `s3` feature
//!
//! Set `default-features = false` on `rf-storage` and any facade enabling
//! `s3` to build without the AWS SDK. Local and memory drivers stay available.
//! Cargo combines features across dependencies.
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
mod local;
mod manager;
mod memory;
pub mod prelude;
#[cfg(feature = "s3")]
mod s3;
/// FileService wrapper over the rf-plugins StoragePort contract.
/// Only available when the `"plugins"` feature is enabled.
#[cfg(feature = "plugins")]
pub mod service;
mod storage;
pub mod storage_manager;
mod stream;

pub use bridge::{AsyncBridge, BridgedStorage};
pub use error::{StorageError, StorageResult};
pub use facade::StorageFacade;
pub use local::LocalStorage;
pub use manager::StorageManager;
pub use memory::MemoryStorage;
#[cfg(feature = "s3")]
pub use s3::{S3Config, S3Storage};
pub use storage::Storage;
pub use storage_manager::{StorageDisk, StorageManagerFacade, GLOBAL_STORAGE};
pub use stream::{detect_content_type, extract_file_name, FileStream};
