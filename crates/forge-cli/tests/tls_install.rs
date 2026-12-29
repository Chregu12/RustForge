use std::{fs, path::Path, process::Command};

const WORKSPACE: &str = "# Keep me\r\n[workspace]\r\nmembers = [\"app\"]\r\nresolver = \"2\"\r\n";
const DRIVERS: [&str; 5] = [
    "sqlx-core",
    "sqlx-mysql",
    "sqlx-postgres",
    "mongodb",
    "tiberius",
];

fn package(path: &Path, name: &str, extra: &str) {
    fs::create_dir_all(path.join("src")).unwrap();
    fs::write(path.join("src/lib.rs"), "").unwrap();
    fs::write(
        path.join("Cargo.toml"),
        format!("[package]\nname = \"{name}\"\nversion = \"1.0.0\"\nedition = \"2021\"\n{extra}"),
    )
    .unwrap();
}

fn fixture(dependencies: &str) -> tempfile::TempDir {
    let root = tempfile::Builder::new()
        .prefix("RustForge Zürich ")
        .tempdir()
        .unwrap();
    let dir = root.path();
    for name in DRIVERS {
        package(&dir.join("vendor").join(name), name, "");
    }
    package(&dir.join("crates/rf"), "rf", "");
    package(&dir.join("crates/rf-tls"), "rf-tls", "");
    package(&dir.join("other"), "sqlx-core", "");
    fs::create_dir(dir.join("example")).unwrap();
    fs::write(dir.join("example/Cargo.toml"), WORKSPACE).unwrap();
    package(&dir.join("example/app"), "demo", dependencies);
    root
}

fn run(dir: &Path, args: &[&str], success: bool) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_forge"))
        .current_dir(dir.join("example"))
        .env("CARGO_NET_OFFLINE", "true")
        .env("RF_FRAMEWORK_PATH", dir)
        .args(["tls:install", "--manifest-path", "app/Cargo.toml"])
        .args(args)
        .output()
        .unwrap();
    let trace = String::from_utf8_lossy(&output.stdout).to_string()
        + &String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.success(), success, "{trace}");
    trace
}

fn lock(dir: &Path) {
    assert!(Command::new(env!("CARGO"))
        .current_dir(dir.join("example"))
        .args(["generate-lockfile", "--offline"])
        .status()
        .unwrap()
        .success());
}

#[test]
fn migrates_workspace_once_and_checks_the_locked_resolution() {
    let root = fixture(
        r#"[dependencies]
rf-tls = { path = "../../crates/rf-tls" }
sqlx-core = "=1.0.0"
"#,
    );
    let dir = root.path();
    let manifest = dir.join("example/Cargo.toml");
    let member = dir.join("example/app/Cargo.toml");
    let original = fs::read(&member).unwrap();
    assert!(run(dir, &["--dry-run"], true).contains("Would add"));
    assert!(run(dir, &["--check"], false).contains("Missing Cargo overrides"));
    assert_eq!(fs::read_to_string(&manifest).unwrap(), WORKSPACE);
    run(dir, &[], true);
    let installed = fs::read_to_string(&manifest).unwrap();
    assert!(installed.starts_with(WORKSPACE));
    assert!(!installed.replace("\r\n", "").contains('\n'));
    for name in DRIVERS {
        assert_eq!(installed.matches(&format!("{name} = ")).count(), 1);
    }
    assert_eq!(original, fs::read(&member).unwrap());
    assert!(run(dir, &[], true).contains("already installed"));
    assert_eq!(fs::read_to_string(&manifest).unwrap(), installed);
    assert!(run(dir, &["--check"], false).contains("locked graph"));
    assert!(!dir.join("example/Cargo.lock").exists());
    lock(dir);
    let locked = fs::read(dir.join("example/Cargo.lock")).unwrap();
    assert!(run(dir, &["--check"], true).contains("Resolved drivers: sqlx-core"));
    assert_eq!(locked, fs::read(dir.join("example/Cargo.lock")).unwrap());
    assert_eq!(fs::read_to_string(&manifest).unwrap(), installed);
}

#[test]
fn protects_existing_overrides_and_unrelated_metadata() {
    let root = fixture("");
    let dir = root.path();
    let manifest = dir.join("example/Cargo.toml");
    let text = format!(
        "{WORKSPACE}\r\n[patch.crates-io]\r\nsqlx-core = {{ path = \"../other\" }} # local\r\n"
    );
    fs::write(&manifest, &text).unwrap();
    assert!(run(dir, &[], false).contains("Conflicting override"));
    assert_eq!(fs::read_to_string(&manifest).unwrap(), text);
    let text = format!("{WORKSPACE}\r\n[patch.crates-io]\r\nanother = {{ package = \"sqlx-core\", path = \"../other\" }} # local\r\n");
    fs::write(&manifest, &text).unwrap();
    assert!(run(dir, &[], false).contains("under alias another"));
    assert_eq!(fs::read_to_string(&manifest).unwrap(), text);
    let text = text.replace("sqlx-core", "unrelated");
    fs::write(&manifest, &text).unwrap();
    assert!(run(dir, &[], true).contains("Installed"));
    assert!(fs::read_to_string(&manifest)
        .unwrap()
        .contains("another = { package = \"unrelated\", path = \"../other\" } # local"));
}

#[test]
fn never_certifies_unrelated_or_bypassed_dependencies() {
    let root = fixture("");
    run(root.path(), &[], true);
    lock(root.path());
    assert!(run(root.path(), &["--check"], false).contains("no rf-tls"));
    let root = fixture(
        r#"[dependencies]
rf-tls = { path = "../../crates/rf-tls" }
sqlx-core = { path = "../../other" }
"#,
    );
    run(root.path(), &[], true);
    lock(root.path());
    assert!(run(root.path(), &["--check"], false).contains("resolved a different sqlx-core"));
}
