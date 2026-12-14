use std::{fs, path::Path, process::Command};

fn generate(directory: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_forge"));
    command
        .current_dir(directory)
        .args(["deploy", "generate", "--name", "blog-server", "--port", "3001"]);
    command
}

#[test]
fn uses_the_pinned_toolchain_and_keeps_databases_private() {
    let temp = tempfile::tempdir().unwrap();
    let output = generate(temp.path())
        .args(["--postgres", "16", "--redis", "--kubernetes"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let dockerfile = fs::read_to_string(temp.path().join("Dockerfile")).unwrap();
    let version = include_str!("../../../rust-toolchain.toml")
        .parse::<toml::Table>()
        .unwrap();
    let rust = version["toolchain"]["channel"].as_str().unwrap();
    assert!(dockerfile.contains(&format!("FROM rust:{rust}-bookworm")));
    assert!(dockerfile.contains("cargo build --locked --release --bin blog-server"));
    assert!(dockerfile.contains("EXPOSE 3001"));
    let compose = fs::read_to_string(temp.path().join("docker-compose.yml")).unwrap();
    assert!(compose.contains("POSTGRES_PASSWORD:?"));
    assert!(!compose.contains("postgres:postgres@"));
    assert!(!compose.contains("5432:5432"));
    assert!(!compose.contains("6379:6379"));
    assert!(temp.path().join("k8s/deployment.yaml").is_file());
    assert!(temp.path().join("k8s/service.yaml").is_file());
}

#[test]
fn refuses_existing_output_before_writing_other_files() {
    let temp = tempfile::tempdir().unwrap();
    let existing = temp.path().join("docker-compose.yml");
    fs::write(&existing, "untouched").unwrap();
    let output = generate(temp.path()).output().unwrap();
    assert!(!output.status.success());
    assert_eq!(fs::read_to_string(existing).unwrap(), "untouched");
    assert!(!temp.path().join("Dockerfile").exists());
}
