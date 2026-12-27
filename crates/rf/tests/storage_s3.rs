#![cfg(feature = "s3")]

use rf::prelude::*;
use std::time::Duration;

fn fixture() -> S3Config {
    let port = std::env::var("RF_FIXTURE_PORT")
        .expect("use scripts/reference-app-storage.py")
        .parse::<u16>()
        .unwrap();
    S3Config {
        endpoint: Some(format!("http://127.0.0.1:{port}")),
        bucket: "rf-uploads".into(),
        region: "us-east-1".into(),
        path_style: true,
        access_key: std::env::var("RF_FIXTURE_ID").unwrap(),
        secret_key: std::env::var("RF_FIXTURE_SECRET").unwrap(),
    }
}

#[auto_await]
async fn upload(config: S3Config, key: &str) -> Result<(), String> {
    Storage::configure_s3_disk("reports", config)?;
    let disk = Storage::disk("reports");
    disk.put(key, vec![0, 9, 255])?;
    assert_eq!(disk.get(key).await?, [0, 9, 255]);
    assert!(disk.get_bounded_async(key, 2).is_err());
    assert_eq!(disk.get_bounded_async(key, 3)?, [0, 9, 255]);
    assert_eq!(disk.size(key)?, 3);
    assert!(disk.exists(key).await?);
    Ok(())
}

#[tokio::test]
#[ignore = "use scripts/reference-app-storage.py --test-facade with a disposable loopback bucket"]
async fn named_s3_disk_works_with_sync_and_async_callers() {
    let root = tempfile::tempdir().unwrap();
    Storage::set_root(root.path());
    let config = fixture();
    let key = "reports/2026/summary + total.txt";
    let sibling = "reports/2026-other/summary.txt";
    upload(config.clone(), key).await.unwrap();
    let disk = Storage::disk("reports");
    disk.check_async().await.unwrap();
    assert_eq!(disk.get(key).unwrap(), [0, 9, 255]);
    assert_eq!(disk.size(key).unwrap(), 3);
    disk.put(sibling, vec![]).unwrap();
    assert_eq!(
        disk.get_bounded_async(sibling, 0).await.unwrap(),
        Vec::<u8>::new()
    );
    assert_eq!(disk.files_in("reports/2026").unwrap(), [key]);
    assert_eq!(disk.files_in_async("reports/2026/").await.unwrap(), [key]);
    assert!(!Storage::exists(key));
    let expiry = Duration::from_secs(120);
    for url in [
        disk.temporary_url(key, expiry).unwrap().unwrap(),
        disk.temporary_url_async(key, expiry)
            .await
            .unwrap()
            .unwrap(),
    ] {
        use std::io::Write;
        use std::process::{Command, Stdio};
        assert!(url.starts_with(&format!(
            "{}/rf-uploads/",
            config.endpoint.as_ref().unwrap()
        )));
        let mut curl = Command::new("curl")
            .args([
                "-q",
                "--config",
                "-",
                "--silent",
                "--fail",
                "--noproxy",
                "*",
                "--max-time",
                "5",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(curl.stdin.take().unwrap(), "url = \"{url}\"").unwrap();
        let result = curl.wait_with_output().unwrap();
        assert!(result.status.success(), "signed download failed");
        assert_eq!(result.stdout, [0, 9, 255]);
    }
    let mut invalid = config;
    invalid.secret_key.clear();
    assert!(Storage::configure_s3_disk("reports", invalid)
        .await
        .is_err());
    assert!(Storage::disk("reports").exists(key).unwrap());
    Storage::configure_local_disk("reports", root.path().join("local")).unwrap();
    assert!(!Storage::disk("reports").exists(key).unwrap());
    disk.delete_async(key).await.unwrap();
    disk.delete(sibling).unwrap();
    assert!(!disk.exists_async(key).await.unwrap());
    assert!(disk.get(key).is_err());
}

#[tokio::test]
async fn local_and_unknown_disks_enforce_limits_and_keep_their_bindings() {
    let root = tempfile::tempdir().unwrap();
    let missing = Storage::disk("private");
    Storage::configure_local_disk("private", root.path()).unwrap();
    assert!(missing.get_async("blob").await.is_err());
    let disk = Storage::disk("private");
    disk.check_async().await.unwrap();
    disk.put_async("blob", vec![4; 16]).await.unwrap();
    assert!(disk.get_bounded_async("blob", 15).await.is_err());
    assert_eq!(disk.get_bounded_async("blob", 16).await.unwrap(), [4; 16]);
    disk.put_async("empty", vec![]).await.unwrap();
    assert!(disk.get_bounded_async("empty", 0).await.unwrap().is_empty());
    assert!(disk.get_async("../outside").await.is_err());
    let dummy = S3Config {
        bucket: "fixture".into(),
        region: "us-east-1".into(),
        access_key: "demo".into(),
        secret_key: "demo".into(),
        endpoint: Some("http://127.0.0.1:1".into()),
        path_style: true,
    };
    assert!(
        Storage::configure_s3_disk(&Storage::disk_name(), dummy.clone())
            .await
            .is_err()
    );
    Storage::configure_s3_disk("private", dummy).await.unwrap();
    let remote = Storage::disk("private");
    for key in [
        "/",
        "",
        "../file",
        "dir/../file",
        "dir//file",
        "/file",
        "dir\\file",
    ] {
        assert!(remote
            .get_async(key)
            .await
            .unwrap_err()
            .contains("Invalid object key"));
    }
    assert_eq!(disk.size("blob").unwrap(), 16);
    assert!(remote.append("blob", vec![]).is_err());
}
