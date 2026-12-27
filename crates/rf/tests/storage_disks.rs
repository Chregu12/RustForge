use rf::prelude::*;
use std::{path::Path, process::Command};

fn configure(root: &Path) {
    for disk in ["documents", "images"] {
        Storage::configure_local_disk(disk, root.join(disk)).unwrap();
    }
}

#[test]
fn public_urls_preserve_directories_and_encode_filename_bytes() {
    let expected = "/storage/reports/R%C3%A9sum%C3%A9%20%2B%20%231%3F%25.pdf";
    assert_eq!(Storage::url("reports/Résumé + #1?%.pdf").unwrap(), expected);
    assert_eq!(
        storage!(url: "reports/Résumé + #1?%.pdf").unwrap(),
        expected
    );
    for invalid in ["", "//file", "../file", "a/./b", "a//b", "a\\b", "a\nb"] {
        assert!(Storage::url(invalid).is_err());
    }
}

#[test]
fn named_disks_persist_between_processes() {
    const CHILD_ROOT: &str = "RF_TEST_STORAGE_READER_ROOT";
    if let Some(root) = std::env::var_os(CHILD_ROOT) {
        configure(Path::new(&root));
        assert_eq!(Storage::disk("documents").get("file").unwrap(), b"text");
        assert_eq!(storage!(disk: "images").get("file").unwrap(), b"image");
        return;
    }

    let root = tempfile::tempdir().unwrap();
    configure(root.path());
    let default = Storage::disk_name();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            storage!(disk: "documents")
                .put("file", b"text".to_vec())
                .unwrap()
        });
        scope.spawn(|| {
            Storage::disk("images")
                .put("file", b"image".to_vec())
                .unwrap()
        });
    });
    assert_eq!(Storage::disk_name(), default);
    assert!(Storage::disk("missing").get("file").is_err());
    let child = Command::new(std::env::current_exe().unwrap())
        .env(CHILD_ROOT, root.path())
        .args(["--exact", "named_disks_persist_between_processes"])
        .output()
        .unwrap();
    assert!(child.status.success(), "{child:?}");
    assert!(String::from_utf8_lossy(&child.stdout).contains("1 passed"));
}
