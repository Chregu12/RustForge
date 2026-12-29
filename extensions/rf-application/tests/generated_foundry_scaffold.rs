#[path = "fixtures/scaffold_application.rs"]
mod scaffold_application;

use rf_plugins::{CommandStatus, ExecutionOptions, ResponseFormat};
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

const GENERATED_TESTS: &str = include_str!("fixtures/foundry_scaffold_checks.rs");
const SQLITE_AUTH_TESTS: &str = include_str!("fixtures/foundry_sqlite_auth_checks.rs");
const FIXTURE_APPLICATION: &str = include_str!("fixtures/scaffold_application.rs");

#[tokio::test]
#[ignore = "generates and compiles an independent Foundry crate with Cargo"]
async fn generated_foundry_command_and_auth_crate_passes() {
    verify_generated_app(false).await;
}

#[tokio::test]
#[ignore = "generates and compiles a standalone SQLite authentication application"]
async fn generated_foundry_sqlite_auth_crate_passes() {
    verify_generated_app(true).await;
}

async fn verify_generated_app(sqlite: bool) {
    let scratch = tempfile::Builder::new()
        .prefix("Foundry Cargo Zürich ")
        .tempdir()
        .unwrap();
    let source = scratch.path().join("src");
    fs::create_dir(&source).unwrap();
    let app_root = source.join("app");
    let web = app_root.join("http");
    let app = scaffold_application::scaffold_app(
        scratch.path(),
        json!({
            "FOUNDRY_COMMANDS": app_root.join("commands"),
            "FOUNDRY_JOBS": app_root.join("jobs"),
            "FOUNDRY_HTTP_CONTROLLERS": web.join("controllers"),
            "FOUNDRY_HTTP_ROUTES": web.join("routes"),
            "FOUNDRY_HTTP_REQUESTS": web.join("requests"),
            "FOUNDRY_HTTP_MIDDLEWARE": web.join("middleware"),
        }),
    );
    let run = |command: &'static str, args| {
        app.dispatch(
            command,
            args,
            ResponseFormat::Json,
            ExecutionOptions::default(),
        )
    };
    let auth_args = if sqlite {
        vec!["--sqlite".to_owned()]
    } else {
        vec![]
    };
    let auth = run("make:auth", auth_args).await.unwrap();
    assert_eq!(auth.status, CommandStatus::Success);
    assert!(fs::read_to_string(app_root.join("mod.rs"))
        .unwrap()
        .contains("pub mod http;"));
    assert!(fs::read_to_string(web.join("kernel.rs"))
        .unwrap()
        .contains(".merge(crate::app::http::routes::auth::routes())"));
    assert!(run("make:command", vec!["a name with spaces".to_owned()])
        .await
        .is_err());
    assert!(!app_root.join("commands").exists());

    for (generator, name) in [
        ("make:command", "sync-external-api"),
        ("make:job", "PublishReports"),
        ("make:middleware", "RequireCredentials"),
    ] {
        let result = run(generator, vec![name.to_owned()]).await.unwrap();
        assert_eq!(result.status, CommandStatus::Success);
    }

    let tests = if sqlite {
        SQLITE_AUTH_TESTS
    } else {
        GENERATED_TESTS
    };
    fs::write(source.join("lib.rs"), tests).unwrap();
    fs::write(source.join("scaffold_application.rs"), FIXTURE_APPLICATION).unwrap();
    let package = Path::new(env!("CARGO_MANIFEST_DIR"));
    let extensions = package.parent().unwrap();
    let workspace = extensions.parent().unwrap();
    let path = |directory: &str| serde_json::to_string(&extensions.join(directory)).unwrap();
    let sqlite_dependencies = if sqlite {
        let crates = workspace.join("crates");
        let crate_path = |directory: &str| serde_json::to_string(&crates.join(directory)).unwrap();
        format!(
            r#"rf-auth = {{ path = {} }}
rf-web = {{ path = {}, features = ["session-sqlite"] }}
sqlx = {{ version = "0.9.1", default-features = false, features = ["runtime-tokio", "sqlite"] }}
tokio = {{ version = "1", features = ["rt", "sync"] }}"#,
            crate_path("rf-auth"),
            crate_path("rf-web"),
        )
    } else {
        String::new()
    };
    let overrides = transport_patches::section();
    let manifest = format!(
        r#"[package]
name = "foundry-generated-command-fixture"
version = "0.1.0"
edition = "2021"

[workspace]
{overrides}

[dependencies]
async-trait = "0.1"
axum = "0.8"
rf-api = {{ path = {} }}
rf-application = {{ path = {} }}
rf-domain = {{ path = {} }}
rf-plugins = {{ path = {} }}
serde = {{ version = "1", features = ["derive"] }}
serde_json = "1"
{sqlite_dependencies}

[dev-dependencies]
tempfile = "3"
tokio = {{ version = "1", features = ["macros", "rt"] }}
tower = {{ version = "0.5", features = ["util"] }}
"#,
        path("rf-api"),
        path("rf-application"),
        path("rf-domain"),
        path("rf-plugins"),
    );
    fs::write(scratch.path().join("Cargo.toml"), manifest).unwrap();
    fs::copy(
        workspace.join("Cargo.lock"),
        scratch.path().join("Cargo.lock"),
    )
    .unwrap();

    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let child_target = std::env::var_os("RF_FOUNDRY_GENERATED_TARGET")
        .map(PathBuf::from)
        .unwrap_or_else(|| scratch.path().join("target"));
    let output = Command::new(cargo)
        .current_dir(scratch.path())
        .env("CARGO_TARGET_DIR", child_target)
        .args(["test", "-j", "1", "--offline", "--", "--test-threads=1"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stdout}\n{stderr}");
    let expected_tests: &[_] = if sqlite {
        &[
            "configured_sqlite_auth_persists_accounts_and_revokes_sessions_across_restarts",
            "sqlite_auth_requires_startup_configuration",
        ]
    } else {
        &[
            "generated_command_and_job_report_unimplemented_work",
            "generated_auth_endpoints_validate_then_return_501",
            "generated_middleware_cannot_admit_a_placeholder_credential",
        ]
    };
    for test in expected_tests {
        let success = format!("test tests::{test} ... ok");
        assert!(
            stdout.lines().any(|line| line == success),
            "fixture test {test} did not pass:\n{stdout}"
        );
    }
    // Nested cargo output must not count as another required outer test.
    for line in stdout.lines() {
        println!("foundry | {line}");
    }
}

#[path = "../../../tests/transport_patches.rs"]
mod transport_patches;
