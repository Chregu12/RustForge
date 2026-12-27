#![deny(warnings)]

use std::time::Duration;

use rf::prelude::{auto_await, controller, storage, Storage};

const DISK: &str = "storage-await-test";
const FILE: &str = "folder/example.txt";

mod foreign {
    pub struct Storage;
    pub struct Disk;

    impl Storage {
        pub fn disk(_: &str) -> Disk {
            Disk
        }
    }

    impl Disk {
        pub fn get_async(&self) -> &'static str {
            "synchronous foreign method"
        }
    }
}

struct Uploads;

#[controller]
impl Uploads {
    pub fn round_trip() -> Result<Vec<u8>, String> {
        Storage::disk(DISK).put(FILE, b"hello".to_vec())?;
        let disk = rf::Storage::disk(DISK);
        disk.check_async()?;
        let alias = storage!(disk: "storage-await-test");
        assert_eq!(alias.get(FILE).await?, b"hello");
        assert!(storage!(disk: "storage-await-test").exists(FILE)?);
        assert!(disk.exists_async(FILE)?);
        assert_eq!(disk.size(FILE).await?, 5);
        assert_eq!(disk.files()?, vec![FILE]);
        assert_eq!(disk.files_in_async("folder").await?, vec![FILE]);

        if let Some(disk) = Some(foreign::Storage::disk("foreign")) {
            assert_eq!(disk.get_async(), "synchronous foreign method");
        }
        {
            let disk = foreign::Storage::disk("foreign");
            assert_eq!(disk.get_async(), "synchronous foreign method");
        }

        let contents = disk.get_bounded_async(FILE, 5)?;
        assert_eq!(
            rf::prelude::Storage::disk(DISK).get_async(FILE).await?,
            contents
        );
        assert_eq!(disk.temporary_url(FILE, Duration::from_secs(60))?, None);
        disk.delete_async(FILE)?;
        assert!(!disk.exists(FILE)?);
        Ok(contents)
    }
}

#[auto_await]
fn read_then_delete() -> Result<Vec<u8>, String> {
    let disk = Storage::disk(DISK);
    disk.put_async(FILE, b"another file".to_vec())?;
    let contents = disk.get(FILE).await?;
    disk.delete(FILE).await?;

    let other = foreign::Storage::disk("foreign");
    let stored = {
        let other = Storage::disk(DISK);
        async move { other.files_async() }
    }
    .await?;
    assert!(stored.is_empty());
    assert_eq!(other.get_async(), "synchronous foreign method");

    Ok(contents)
}

#[auto_await]
fn legacy_static_get(path: &str) -> Result<Vec<u8>, String> {
    Storage::get(path)
}

#[auto_await]
fn foreign_calls_stay_sync() -> &'static str {
    let disk = foreign::Storage::disk("foreign");
    disk.get_async()
}

#[cfg(feature = "s3")]
#[auto_await]
fn configure_remote(config: rf::services::storage::S3Config) -> Result<(), String> {
    ::rf::Storage::configure_s3_disk("storage-async-compile-test", config)?;
    Ok(())
}

#[tokio::test]
async fn named_storage_disk_calls_accept_implicit_and_explicit_awaits() {
    let root = tempfile::tempdir().unwrap();
    Storage::configure_local_disk(DISK, root.path()).unwrap();

    assert_eq!(Uploads::round_trip().await.unwrap(), b"hello");
    assert_eq!(read_then_delete().await.unwrap(), b"another file");
    assert!(!root.path().join(FILE).exists());
    assert_eq!(foreign_calls_stay_sync(), "synchronous foreign method");
    let _: fn(&str) -> Result<Vec<u8>, String> = legacy_static_get;
    #[cfg(feature = "s3")]
    let _ = configure_remote;
}
