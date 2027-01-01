use std::{fs, path::Path, process::Command};

fn forge(root: &Path, args: &[&str], success: bool) -> String {
    let result = Command::new(env!("CARGO_BIN_EXE_forge"))
        .current_dir(root)
        .env("RF_ARTIFACT_KEYS", root.join("keys"))
        .args(args)
        .output()
        .unwrap();
    assert_eq!(result.status.success(), success, "{result:?}");
    String::from_utf8(result.stderr).unwrap()
}

#[test]
fn local_install_and_file_commands() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let input = root.join("app.bin");
    fs::write(&input, b"app contents").unwrap();
    assert!(forge(root, &["artifact:encrypt", "app.bin"], false).contains("artifact:install"));
    forge(root, &["artifact:install"], true);
    forge(root, &["artifact:encrypt", "app.bin"], true);
    forge(root, &["artifact:install"], false);
    forge(root, &["artifact:decrypt", "app.bin.rfa"], false);
    assert_eq!(fs::read(&input).unwrap(), b"app contents");
    forge(
        root,
        &["artifact:decrypt", "app.bin.rfa", "--output", "copy"],
        true,
    );
    assert_eq!(fs::read(root.join("copy")).unwrap(), b"app contents");
    fs::remove_file(&input).unwrap();
    forge(root, &["artifact:decrypt", "app.bin.rfa"], true);
    assert_eq!(fs::read(input).unwrap(), b"app contents");
}
