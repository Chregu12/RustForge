use crate::StorageManagerFacade;
use std::{
    future::Future,
    io,
    path::Path,
    sync::{Arc, RwLock},
};
use tempfile::{Builder, TempDir};

tokio::task_local! {
    pub(crate) static ACTIVE_FAKE: StorageFake;
}

struct FakeStorage {
    directory: TempDir,
    manager: RwLock<StorageManagerFacade>,
    public_mount: String,
}

/// An isolated on-disk fake for [`crate::StorageFacade`].
///
/// Files remain available for assertions while any handle or active scope
/// owns the fake. Dropping the last owner removes its directory, including
/// on unwind or cancellation. Clones refer to the same files.
#[derive(Clone)]
pub struct StorageFake(Arc<FakeStorage>);

impl StorageFake {
    pub(crate) fn new() -> io::Result<Self> {
        let mut builder = Builder::new();
        builder.prefix("rf-storage-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let directory = builder.tempdir()?;
        let manager = RwLock::new(StorageManagerFacade::rooted_at(directory.path().into()));
        let public_mount = format!("/_rustforge/storage-fake/{}", uuid::Uuid::new_v4());
        Ok(Self(Arc::new(FakeStorage {
            directory,
            manager,
            public_mount,
        })))
    }

    pub(crate) fn manager(&self) -> &RwLock<StorageManagerFacade> {
        &self.0.manager
    }

    pub(crate) fn public_mount(&self) -> &str {
        &self.0.public_mount
    }

    /// Bind this fake while polling the future, including across awaits.
    /// Spawned tasks do not inherit the binding. Wrap their futures in
    /// `fake.scope(...)` explicitly if they also use the fake.
    pub fn scope<F: Future>(&self, future: F) -> impl Future<Output = F::Output> + use<F> {
        ACTIVE_FAKE.scope(self.clone(), future)
    }

    /// Bind this fake for a synchronous closure, restoring any outer scope
    /// on return or unwind.
    pub fn scope_sync<T>(&self, run: impl FnOnce() -> T) -> T {
        ACTIVE_FAKE.sync_scope(self.clone(), run)
    }

    /// The fake's private storage directory.
    pub fn root(&self) -> &Path {
        self.0.directory.path()
    }

    /// Assert that the fake contains a file at the given key.
    #[track_caller]
    pub fn assert_exists(&self, key: &str) {
        assert!(
            self.manager().read().unwrap().exists(key),
            "Expected fake storage file {key:?}"
        );
    }

    /// Assert that no entry exists at the given key in this fake.
    #[track_caller]
    pub fn assert_missing(&self, key: &str) {
        let manager = self.manager().read().unwrap();
        let path = manager.resolve(key).expect("Invalid fake storage key");
        match std::fs::symlink_metadata(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Ok(_) => panic!("Unexpected fake storage entry {key:?}"),
            Err(error) => panic!("Could not check fake storage key {key:?}: {error}"),
        }
    }

    /// Assert the actual bytes of a file at the given key in this fake.
    #[track_caller]
    pub fn assert_contents(&self, key: &str, expected: impl AsRef<[u8]>) {
        let actual = self
            .manager()
            .read()
            .unwrap()
            .get(key)
            .unwrap_or_else(|error| panic!("Could not read fake storage file {key:?}: {error}"));
        assert_eq!(
            actual,
            expected.as_ref(),
            "Fake storage contents for {key:?}"
        );
    }
}
