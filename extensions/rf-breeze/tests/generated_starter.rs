use rf_breeze::{BreezeScaffold, InstallOptions};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

#[tokio::test]
#[ignore = "compiles and exercises a standalone generated Breeze application"]
async fn generated_starter_works_over_http() {
    let project = tempfile::Builder::new()
        .prefix("Breeze Zürich ")
        .tempdir()
        .unwrap();
    let basic = project.path().join("basic");
    let verified_only = project.path().join("verified-only");
    let scaffold = BreezeScaffold::new(project.path()).unwrap();
    for (output_dir, reset, verify) in [
        (None, true, true),
        (Some(basic), false, false),
        (Some(verified_only), false, true),
    ] {
        scaffold
            .install(&InstallOptions {
                output_dir,
                with_password_reset: reset,
                with_email_verification: verify,
                with_api: true,
            })
            .await
            .unwrap();
    }
    for (directory, reset_enabled) in [("", true), ("basic", false), ("verified-only", false)] {
        let login = fs::read_to_string(
            project
                .path()
                .join(directory)
                .join("resources/views/auth/login.blade.html"),
        )
        .unwrap();
        assert_eq!(login.contains("/password/forgot"), reset_enabled);
    }
    let source = project.path().join("src");
    for (directory, content) in [
        ("controllers", "pub mod auth;\npub mod dashboard;\n"),
        ("routes", "pub mod auth;\npub mod api;\n#[path = \"../../basic/src/routes/auth.rs\"]\npub mod basic;\n#[path = \"../../verified-only/src/routes/auth.rs\"]\npub mod verified_only;\n"),
    ] {
        fs::write(source.join(directory).join("mod.rs"), content).unwrap();
    }
    fs::write(
        source.join("lib.rs"),
        include_str!("fixtures/starter.rs.in"),
    )
    .unwrap();
    let package = Path::new(env!("CARGO_MANIFEST_DIR"));
    let auth_source = package.parent().unwrap().join("rf-auth-scaffolding");
    let path = serde_json::to_string(&auth_source).unwrap();
    let overrides = transport_patches::section();
    fs::write(
        project.path().join("Cargo.toml"),
        format!(
            r#"[package]
name = "generated-breeze-fixture"
version = "0.1.0"
edition = "2021"

[workspace]
{overrides}

[dependencies]
axum = "0.8"
rf-auth-scaffolding = {{ path = {path} }}

[dev-dependencies]
async-trait = "0.1"
reqwest = {{ version = "0.12", default-features = false, features = ["json"] }}
tempfile = "3"
serde_json = "1"
tokio = {{ version = "1", features = ["macros", "rt", "net", "time"] }}
urlencoding = "2.1"
"#
        ),
    )
    .unwrap();
    fs::copy(
        package.join("../../Cargo.lock"),
        project.path().join("Cargo.lock"),
    )
    .unwrap();

    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let target = std::env::var_os("RF_BREEZE_GENERATED_TARGET")
        .map(PathBuf::from)
        .unwrap_or_else(|| project.path().join("target"));
    let output = Command::new(cargo)
        .current_dir(project.path())
        .env("CARGO_TARGET_DIR", target)
        .args([
            "test",
            "--offline",
            "-j",
            "1",
            "--",
            "--test-threads=1",
            "--nocapture",
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("sqlite_browser_workflow"));
    assert!(stdout.contains("starter_options_are_enforced"));
    if std::env::var_os("RF_BREEZE_TEST_POSTGRES_URL").is_some() {
        assert!(stdout.contains("postgres browser workflow verified"));
    }
    // Keep the nested counts distinct from the single outer test in CI.
    for line in stdout.lines() {
        println!("starter | {line}");
    }
}

#[path = "../../../tests/transport_patches.rs"]
mod transport_patches;
