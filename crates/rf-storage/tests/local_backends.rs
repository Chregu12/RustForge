use rf_storage::prelude::*;
use std::sync::Arc;

#[tokio::test]
async fn local_and_memory_disks_work_with_the_sync_bridge() {
    let root = tempfile::tempdir().unwrap();
    let local = Arc::new(LocalStorage::new(root.path(), "/files").await.unwrap());
    let memory = Arc::new(MemoryStorage::new());
    let mut disks = StorageManager::new();
    disks.add_disk("local", local.clone());
    disks.add_disk("memory", memory);
    disks.set_default("memory");
    disks
        .disk_default()
        .unwrap()
        .put("object.txt", b"memory".to_vec())
        .await
        .unwrap();

    let bridge = BridgedStorage::from_arc(disks.disk("local").unwrap().clone(), AsyncBridge::new());
    assert!(!bridge.exists("object.txt").unwrap());
    bridge.put("object.txt", b"local".to_vec()).unwrap();
    assert_eq!(bridge.get("object.txt").unwrap(), b"local");
    assert_eq!(local.get("object.txt").await.unwrap(), b"local");
    assert_eq!(
        std::fs::read(root.path().join("object.txt")).unwrap(),
        b"local"
    );
    assert_eq!(
        disks
            .disk_default()
            .unwrap()
            .get("object.txt")
            .await
            .unwrap(),
        b"memory"
    );
}

#[cfg(feature = "plugins")]
mod plugins {
    use super::*;
    use rf_plugins::{CommandError, StoragePort, StoredFile};
    use rf_storage::service::FileService;

    struct LocalPort(LocalStorage);

    fn storage_error(error: StorageError) -> CommandError {
        CommandError::Message(error.to_string())
    }

    #[async_trait::async_trait]
    impl StoragePort for LocalPort {
        async fn put(
            &self,
            disk: &str,
            path: &str,
            contents: Vec<u8>,
        ) -> Result<StoredFile, CommandError> {
            let size = contents.len() as u64;
            self.0.put(path, contents).await.map_err(storage_error)?;
            Ok(StoredFile {
                disk: disk.to_owned(),
                path: path.to_owned(),
                size,
                url: Some(self.0.url(path)),
            })
        }

        async fn get(&self, _: &str, path: &str) -> Result<Vec<u8>, CommandError> {
            self.0.get(path).await.map_err(storage_error)
        }

        async fn delete(&self, _: &str, path: &str) -> Result<(), CommandError> {
            self.0.delete(path).await.map_err(storage_error)
        }

        async fn exists(&self, _: &str, path: &str) -> Result<bool, CommandError> {
            self.0.exists(path).await.map_err(storage_error)
        }

        async fn url(&self, _: &str, path: &str) -> Result<String, CommandError> {
            Ok(self.0.url(path))
        }
    }

    #[tokio::test]
    async fn file_service_uses_a_real_local_disk() {
        let root = tempfile::tempdir().unwrap();
        let port = LocalPort(LocalStorage::new(root.path(), "/files").await.unwrap());
        let service = FileService::new(Arc::new(port));

        let key = service
            .store(b"hello".to_vec(), "nested/object.txt", None)
            .await
            .unwrap();
        assert_eq!(key, "nested/object.txt");
        assert_eq!(std::fs::read(root.path().join(&key)).unwrap(), b"hello");
        assert_eq!(service.read(&key, None).await.unwrap(), b"hello");
        service.delete(&key, None).await.unwrap();
        assert!(!service.exists(&key, None).await.unwrap());
    }
}

#[tokio::test]
async fn scoped_and_read_only_disks_preserve_prefix_and_prevent_mutation() {
    use rf_storage::{LocalStorage, ScopedStorage, Storage};
    use std::{sync::Arc, time::Duration};

    let root = tempfile::tempdir().unwrap();
    let disk = Arc::new(
        LocalStorage::new(root.path(), "https://files.example.test")
            .await
            .unwrap(),
    );
    let scoped = ScopedStorage::new(disk.clone(), "account/visible").unwrap();
    disk.put("account/private.txt", b"outside".to_vec())
        .await
        .unwrap();
    scoped.put("public.txt", b"inside".to_vec()).await.unwrap();
    assert_eq!(scoped.list("").await.unwrap(), ["public.txt"]);
    assert_eq!(
        scoped.get_bounded("public.txt", 6).await.unwrap(),
        b"inside"
    );
    assert!(scoped.get("../private.txt").await.is_err());
    assert!(scoped.get("/account/private.txt").await.is_err());
    assert!(scoped.url("%2e%2e/private.txt").is_empty());
    assert_eq!(
        scoped.url("public.txt"),
        "https://files.example.test/storage/account/visible/public.txt"
    );
    let read_only = scoped.read_only();
    assert!(read_only.copy("public.txt", "copy.txt").await.is_err());
    assert!(read_only
        .move_file("public.txt", "moved.txt")
        .await
        .is_err());
    assert!(read_only.delete("public.txt").await.is_err());
    assert!(read_only
        .temporary_upload_url("upload.txt", Duration::from_secs(10), None)
        .await
        .is_err());
    assert_eq!(
        disk.get("account/visible/public.txt").await.unwrap(),
        b"inside"
    );
}

#[tokio::test]
async fn signed_local_upload_http_validates_grants_and_publishes_once() {
    use rf_storage::{LocalStorage, Storage};
    use std::{sync::Arc, time::Duration};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };

    async fn send(
        address: std::net::SocketAddr,
        method: &str,
        target: &str,
        mime: &str,
        body: &str,
    ) -> String {
        let mut stream = TcpStream::connect(address).await.unwrap();
        let request = format!("{method} {target} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\nContent-Type: {mime}\r\nContent-Length: {}\r\n\r\n{body}", body.len());
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        response.lines().next().unwrap().into()
    }

    let root = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let disk = Arc::new(
        LocalStorage::new(root.path(), "")
            .await
            .unwrap()
            .with_signed_uploads(&format!("http://{address}/uploads"), [42u8; 32], 8)
            .unwrap(),
    );
    let router = disk.clone().upload_router().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let request_path = |url: String| {
        url.parse::<axum::http::Uri>()
            .unwrap()
            .path_and_query()
            .unwrap()
            .to_string()
    };
    let signed = disk
        .temporary_upload_url(
            "photos/private.txt",
            Duration::from_secs(30),
            Some("text/plain"),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(signed.headers["content-type"], "text/plain");
    let target = request_path(signed.url);
    let mut bad = target.clone();
    bad.replace_range(
        bad.len() - 1..,
        if target.ends_with('A') { "B" } else { "A" },
    );
    assert!(send(address, "PUT", &bad, "text/plain", "secret")
        .await
        .contains("403"));
    assert!(send(address, "GET", &target, "text/plain", "")
        .await
        .contains("405"));
    assert!(send(address, "PUT", &target, "image/png", "secret")
        .await
        .contains("415"));
    assert!(send(address, "PUT", &target, "text/plain", "too long!")
        .await
        .contains("413"));
    assert!(!disk.exists("photos/private.txt").await.unwrap());
    let (first, second) = tokio::join!(
        send(address, "PUT", &target, "text/plain", "secret"),
        send(address, "PUT", &target, "text/plain", "secret"),
    );
    assert!(
        first.contains("201") && second.contains("409")
            || first.contains("409") && second.contains("201")
    );
    assert_eq!(disk.get("photos/private.txt").await.unwrap(), b"secret");
    assert!(disk
        .temporary_upload_url("../outside", Duration::from_secs(5), None)
        .await
        .is_err());
    let expired = disk
        .temporary_upload_url("expired", Duration::from_secs(1), None)
        .await
        .unwrap()
        .unwrap();
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert!(send(
        address,
        "PUT",
        &request_path(expired.url),
        "text/plain",
        "secret"
    )
    .await
    .contains("403"));
    server.abort();
}

#[tokio::test]
async fn read_through_warms_small_local_objects_without_overwriting_primary_data() {
    use rf_storage::{LocalStorage, ReadThroughStorage, Storage};
    use std::sync::Arc;

    let folder = tempfile::tempdir().unwrap();
    let primary = Arc::new(
        LocalStorage::new(folder.path().join("new"), "")
            .await
            .unwrap(),
    );
    let fallback = Arc::new(
        LocalStorage::new(folder.path().join("old"), "")
            .await
            .unwrap(),
    );
    let disk = ReadThroughStorage::new(primary.clone(), fallback.clone(), 4);
    fallback.put("small", b"old".to_vec()).await.unwrap();
    fallback.put("large", b"larger".to_vec()).await.unwrap();
    assert!(disk.last_modified("small").await.unwrap().is_some());
    assert!(!primary.exists("small").await.unwrap());
    assert_eq!(disk.get_bounded("small", 4).await.unwrap(), b"old");
    assert_eq!(primary.get("small").await.unwrap(), b"old");
    assert_eq!(disk.get("large").await.unwrap(), b"larger");
    assert!(!primary.exists("large").await.unwrap());
    assert!(disk.get_bounded("large", 3).await.is_err());
    primary.put("small", b"new".to_vec()).await.unwrap();
    assert_eq!(disk.get("small").await.unwrap(), b"new");
    assert_eq!(fallback.get("small").await.unwrap(), b"old");
    assert_eq!(
        primary
            .put_if_absent("small", b"racing".to_vec())
            .await
            .unwrap(),
        Some(false)
    );
    assert_eq!(disk.get("small").await.unwrap(), b"new");

    fallback.put("race", b"old".to_vec()).await.unwrap();
    let (read, write) = tokio::join!(disk.get("race"), primary.put("race", b"new".to_vec()));
    assert!(matches!(read.unwrap().as_slice(), b"old" | b"new"));
    write.unwrap();
    assert_eq!(primary.get("race").await.unwrap(), b"new");

    let read_only = Arc::new(
        rf_storage::ScopedStorage::new(primary, "read-only")
            .unwrap()
            .read_only(),
    );
    let available = ReadThroughStorage::new(read_only.clone(), fallback.clone(), 4);
    assert_eq!(available.get("small").await.unwrap(), b"old");
    let strict = ReadThroughStorage::new(read_only, fallback, 4).with_required_promotion();
    assert!(strict.get("small").await.is_err());
}
