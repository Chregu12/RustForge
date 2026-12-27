//! # rf-storage-facade
//!
//! Laravel-style `Storage` facade for the RustForge framework.
//!
//! `Storage` re-exports the same [`rf_storage::StorageFacade`] as `rf::Storage`.
//! Both names share the local filesystem manager and honor the same fake scope.
//!
//! The default `s3` feature forwards to `rf-storage/s3`. For a local-only
//! build, disable default features here and on other dependencies enabling S3.
//! Selecting an unregistered disk always yields an error on use.
//!
//! # Recommended Usage
//!
//! Prefer the consolidated `rf` crate (`use rf::Storage;`). When depending on
//! this crate directly:
//!
//! ```rust
//! use rf_storage_facade::Storage;
//! ```

pub use rf_storage::StorageFacade as Storage;
pub use rf_storage::{StorageManager, GLOBAL_STORAGE};

pub use rf_storage::{StorageError, StorageFake, StorageResult};

#[cfg(test)]
mod tests {
    use super::{Storage, StorageFake};

    #[test]
    fn reexport_and_direct_facade_use_the_same_fake() {
        let fake: StorageFake = Storage::fake().unwrap();
        fake.scope_sync(|| {
            rf_storage::StorageFacade::put("hello.txt", b"shared".to_vec()).unwrap();
            assert_eq!(Storage::get("hello.txt").unwrap(), b"shared");
        });
        fake.assert_contents("hello.txt", b"shared");
    }
}
