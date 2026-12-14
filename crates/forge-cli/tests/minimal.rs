use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::tempdir;

fn forge(cwd: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_forge"));
    cmd.current_dir(cwd).args(["new", "--minimal"]);
    cmd
}

#[test]
fn minimal_matches_the_readme_and_uses_a_relative_rf_dependency() {
    let temp = tempdir().unwrap();
    let parent = temp.path().join("work space");
    fs::create_dir(&parent).unwrap();
    let project = parent.join("my-blog");
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let result = forge(temp.path())
        .arg("work space/my-blog")
        .arg("--framework")
        .arg(&root)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let manifest = fs::read_to_string(project.join("Cargo.toml")).unwrap();
    let manifest: toml::Value = toml::from_str(&manifest).unwrap();
    assert_eq!(manifest["package"]["name"].as_str(), Some("my-blog"));
    assert_eq!(manifest["dependencies"].as_table().unwrap().len(), 1);
    for profile in ["dev", "release"] {
        assert_eq!(
            manifest["profile"][profile]["package"]["sqlx-macros"]["strip"].as_str(),
            Some("none")
        );
    }
    let path = Path::new(manifest["dependencies"]["rf"]["path"].as_str().unwrap());
    assert!(path.is_relative());
    assert_eq!(
        project.join(path).canonicalize().unwrap(),
        root.join("crates/rf").canonicalize().unwrap()
    );
    let readme = fs::read_to_string(root.join("README.md")).unwrap();
    let example = readme
        .split_once("```rust")
        .unwrap()
        .1
        .split_once("```")
        .unwrap()
        .0;
    assert_eq!(
        fs::read_to_string(project.join("src/main.rs"))
            .unwrap()
            .trim(),
        example.trim()
    );
    assert_eq!(
        fs::read(project.join("rust-toolchain.toml")).unwrap(),
        fs::read(root.join("rust-toolchain.toml")).unwrap()
    );
    assert!(!project.join(".git").exists());
}

#[test]
fn postgres_uses_the_same_handlers_without_the_default_drivers() {
    let temp = tempdir().unwrap();
    let result = forge(temp.path())
        .args(["pg-blog", "--postgres"])
        .env("DATABASE_URL", "postgres://never-embed-this")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let project = temp.path().join("pg-blog");
    let manifest = fs::read_to_string(project.join("Cargo.toml")).unwrap();
    let manifest: toml::Value = toml::from_str(&manifest).unwrap();
    assert_eq!(manifest["dependencies"].as_table().unwrap().len(), 1);
    assert_eq!(
        manifest["dependencies"]["rf"]["default-features"].as_bool(),
        Some(false)
    );
    let source = fs::read_to_string(project.join("src/main.rs")).unwrap();
    assert!(source.contains("DATABASE_URL"));
    assert!(!source.contains("never-embed-this"));
    assert!(!project.join(".env").exists());
    assert!(forge(temp.path())
        .arg("local-blog")
        .status()
        .unwrap()
        .success());
    let local = fs::read_to_string(temp.path().join("local-blog/src/main.rs")).unwrap();
    assert_eq!(
        source.split_once("fn main()").unwrap().0,
        local.split_once("fn main()").unwrap().0
    );
    // A driver selection must never fall through to the starter generator.
    let unsupported = Command::new(env!("CARGO_BIN_EXE_forge"))
        .current_dir(temp.path())
        .args(["new", "starter", "--postgres"])
        .output()
        .unwrap();
    assert!(!unsupported.status.success());
    assert!(!temp.path().join("starter").exists());
}

#[test]
fn minimal_rejects_invalid_input_and_preserves_existing_work() {
    let root = tempdir().unwrap();
    let existing = root.path().join("existing");
    fs::create_dir(&existing).unwrap();
    fs::write(existing.join("Cargo.toml"), "unchanged").unwrap();
    assert!(!forge(root.path())
        .arg("existing")
        .output()
        .unwrap()
        .status
        .success());
    assert_eq!(
        fs::read_to_string(existing.join("Cargo.toml")).unwrap(),
        "unchanged"
    );
    assert!(!existing.join("src").exists());
    for name in ["123abc", "bad name", "build"] {
        assert!(!forge(root.path())
            .arg(name)
            .output()
            .unwrap()
            .status
            .success());
        assert!(!root.path().join(name).exists());
    }
    assert!(!forge(root.path())
        .args(["app", "--framework", "missing"])
        .output()
        .unwrap()
        .status
        .success());
    assert!(!root.path().join("app").exists());
}
