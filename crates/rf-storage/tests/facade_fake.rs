use rf_storage::StorageFacade as Storage;
use std::{future::pending, panic::catch_unwind, sync::Arc};

#[test]
fn fake_preserves_the_global_root_and_contains_configuration_changes() {
    let global = tempfile::tempdir().unwrap();
    let unrelated = tempfile::tempdir().unwrap();
    let previous = Storage::root();
    Storage::try_set_root(global.path()).unwrap();
    Storage::put("same.txt", b"global".to_vec()).unwrap();
    let original_disk = Storage::disk_name();
    let fake = Storage::fake().unwrap();
    let root = fake.root().to_owned();
    fake.scope_sync(|| {
        assert_eq!(Storage::root(), root);
        fake.assert_missing("same.txt");
        Storage::disk("s3");
        assert_eq!(Storage::disk_name(), "s3");
        assert!(Storage::try_set_root(unrelated.path()).is_err());
        assert!(catch_unwind(|| Storage::set_root(unrelated.path())).is_err());
        Storage::put("same.txt", b"fake".to_vec()).unwrap();
        assert!(Storage::put("../escape.txt", Vec::new()).is_err());
    });

    assert_eq!(Storage::root(), global.path());
    assert_eq!(Storage::disk_name(), original_disk);
    assert_eq!(Storage::get_string("same.txt").unwrap(), "global");
    Storage::set_root(previous);
    assert!(std::fs::read_dir(unrelated.path())
        .unwrap()
        .next()
        .is_none());
    fake.assert_exists("same.txt");
    fake.assert_contents("same.txt", b"fake");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let permissions = std::fs::metadata(&root).unwrap().permissions();
        assert_eq!(permissions.mode() & 0o077, 0);
    }
    drop(fake);
    assert!(!root.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fake_scopes_survive_yields_and_isolate_parallel_writers() {
    let first = Storage::fake().unwrap();
    let second = Storage::fake().unwrap();
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let first_barrier = barrier.clone();
    let one = tokio::spawn(first.scope(async move {
        Storage::put("same.txt", b"first".to_vec()).unwrap();
        first_barrier.wait().await;
        assert_eq!(Storage::get_string("same.txt").unwrap(), "first");
        Storage::append("same.txt", b"!".to_vec()).unwrap();
    }));
    let two = tokio::spawn(second.scope(async move {
        Storage::put("same.txt", b"second".to_vec()).unwrap();
        barrier.wait().await;
        assert_eq!(Storage::get_string("same.txt").unwrap(), "second");
    }));
    one.await.unwrap();
    two.await.unwrap();
    first.assert_contents("same.txt", b"first!");
    second.assert_contents("same.txt", b"second");

    // Explicit scopes sharing the same fake serialize synchronous mutations.
    let path = "parallel.txt";
    let tasks = (0..8).map(|_| {
        tokio::spawn(first.scope(async move { Storage::append(path, vec![b'x']).unwrap() }))
    });
    for task in tasks.collect::<Vec<_>>() {
        task.await.unwrap();
    }
    first.assert_contents(path, [b'x'; 8]);
    second.assert_missing(path);
}

#[tokio::test]
async fn nested_fake_scopes_restore_on_unwind_and_cancelled_tasks_clean_up() {
    let outer = Storage::fake().unwrap();
    let inner = Storage::fake().unwrap();
    outer
        .scope(async {
            let nested = catch_unwind(|| {
                inner.scope_sync(|| {
                    assert_eq!(Storage::root(), inner.root());
                    Storage::put("inside.txt", Vec::new()).unwrap();
                    panic!("fixture unwind");
                });
            });
            assert!(nested.is_err());
            assert_eq!(Storage::root(), outer.root());
            assert!(!Storage::exists("inside.txt"));
        })
        .await;
    inner.assert_exists("inside.txt");

    let fake = Storage::fake().unwrap();
    let root = fake.root().to_owned();
    let (started, ready) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(fake.scope(async {
        Storage::put("partial.txt", b"aborted".to_vec()).unwrap();
        started.send(()).unwrap();
        pending::<()>().await;
    }));
    drop(fake);
    ready.await.unwrap();
    assert!(root.join("partial.txt").is_file());
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert!(!root.exists());
}

#[test]
fn facade_urls_encode_the_logical_key_and_use_distinct_fake_mounts() {
    let path = "/docs/annual #é%.txt";
    let encoded = "/docs/annual%20%23%C3%A9%25.txt";
    assert_eq!(Storage::url(path).unwrap(), format!("/storage{encoded}"));
    #[cfg(unix)]
    assert_eq!(Storage::url("a?b").unwrap(), "/storage/a%3Fb");
    assert_eq!(
        Storage::url("%2e%2e/file").unwrap(),
        "/storage/%252e%252e/file"
    );
    for path in [
        "",
        ".",
        "/",
        "../file",
        "docs/../file",
        "//host/file",
        "docs\\file",
        "nul\0file",
    ] {
        assert!(Storage::url(path).is_err(), "{path:?}");
    }

    let first = Storage::fake().unwrap();
    let second = Storage::fake().unwrap();
    let one = first.scope_sync(|| Storage::url(path).unwrap());
    let two = second.scope_sync(|| Storage::url(path).unwrap());
    let expected_prefix = "/_rustforge/storage-fake/";
    let id = one
        .strip_prefix(expected_prefix)
        .unwrap()
        .strip_suffix(encoded)
        .unwrap();
    assert!(uuid::Uuid::parse_str(id).is_ok());
    assert_ne!(one, two);
}
