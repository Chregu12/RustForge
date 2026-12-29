use std::{fs, process::Command};

use rf_scaffold::{
    generators::{MigrationGenerator, RepositoryGenerator},
    project::ProjectScaffolder,
    ModelOptions, ProjectOptions, ProjectType, ScaffoldEngine, ScaffoldError,
};

#[tokio::test]
#[ignore = "compiles an isolated application with the generated Rust code"]
async fn generated_models_and_handlers_compile_and_their_tests_pass() {
    let directory = tempfile::Builder::new()
        .prefix("generated project Zürich ")
        .tempdir()
        .unwrap();
    check_portable_names(directory.path()).await;

    let engine = ScaffoldEngine::new(directory.path()).unwrap();
    engine
        .generate_model(
            "User",
            &ModelOptions {
                fields: vec![("nickname", "Option<String>"), ("score", "f64")],
                with_migration: false,
                with_factory: false,
            },
        )
        .await
        .unwrap();
    engine
        .generate_model(
            "ComplexUser",
            &ModelOptions {
                fields: vec![
                    ("events", "Vec<(i64, String)>"),
                    ("joined_at", "NaiveDateTime"),
                    ("seen_at", "Option<NaiveDateTime>"),
                ],
                with_migration: false,
                with_factory: false,
            },
        )
        .await
        .unwrap();
    engine
        .generate_controller("UserController", true)
        .await
        .unwrap();
    engine
        .generate_controller("ExampleController", false)
        .await
        .unwrap();
    engine.generate_service("ImportService").await.unwrap();
    RepositoryGenerator::new(&engine)
        .generate("UserRepository", "User")
        .await
        .unwrap();

    fs::write(
        directory.path().join("Cargo.toml"),
        r#"
[package]
name = "generated-scaffold-smoke"
version = "0.1.0"
edition = "2021"

[workspace]

[dependencies]
async-trait = "0.1"
anyhow = "1"
axum = "0.8"
jiff = { version = "0.2", features = ["serde"] }
serde = { version = "1", features = ["derive"] }
serde_json = "1"
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
"#,
    )
    .unwrap();
    fs::write(
        directory.path().join("src/lib.rs"),
        r#"
mod models { pub mod user; pub mod complex_user; }
mod controllers { pub mod user_controller; pub mod example_controller; }
mod repositories { pub mod user_repository; }
mod services { pub mod import_service; }
"#,
    )
    .unwrap();

    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let target = std::env::var_os("RF_SCAFFOLD_TEST_TARGET_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| directory.path().join("target"));
    let output = Command::new(cargo)
        .current_dir(directory.path())
        .args(["test", "--offline", "-j", "1"])
        .env("CARGO_TARGET_DIR", target)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "generated code failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    for proof in [
        "test_new_user",
        "show_includes_the_requested_id",
        "scaffolded_handlers_report_unimplemented_operations",
        "test_service_execute",
        "test_repository",
    ] {
        assert!(
            stdout.contains(proof),
            "missing generated test {proof}:\n{stdout}"
        );
    }
}

async fn check_portable_names(directory: &std::path::Path) {
    let base = directory.join("base path Zürich");
    let engine = ScaffoldEngine::new(&base).unwrap();
    let scaffolder = ProjectScaffolder::new(&engine);
    for name in [
        "",
        "..",
        "with space",
        "nested/folder",
        r"nested\folder",
        "Élan",
        "COM1",
    ] {
        let invalid = scaffolder
            .create(&ProjectOptions {
                name,
                project_type: ProjectType::Cli,
                with_auth: false,
                with_database: false,
            })
            .await;
        assert!(
            matches!(invalid, Err(ScaffoldError::InvalidName(_))),
            "unexpected result for package name {name:?}: {invalid:?}"
        );
    }

    for name in [
        "bad/name",
        r"bad\name",
        "bad name",
        "nul",
        "n-u-l",
        "self",
        "3Post",
    ] {
        let result = engine.generate_controller(name, true).await;
        assert!(
            matches!(result, Err(ScaffoldError::InvalidName(_))),
            "unexpected result for controller name {name:?}: {result:?}"
        );
    }

    let model_options = ModelOptions {
        fields: vec![("Name", "String"), ("name", "String")],
        with_migration: true,
        with_factory: false,
    };
    assert!(matches!(
        engine.generate_model("Book", &model_options).await,
        Err(ScaffoldError::InvalidName(_))
    ));
    assert!(matches!(
        engine.generate_migration("unsafe/name").await,
        Err(ScaffoldError::InvalidName(_))
    ));
    let migration = MigrationGenerator::new(&engine);
    assert!(matches!(
        migration
            .generate_for_model("Book", "invalid-table", &[])
            .await,
        Err(ScaffoldError::InvalidName(_))
    ));
    assert!(matches!(
        migration
            .generate_for_model("Book", "books", &[("ID", "i64")])
            .await,
        Err(ScaffoldError::InvalidName(_))
    ));
    assert!(matches!(
        engine.generate_service("New<Service>").await,
        Err(ScaffoldError::InvalidName(_))
    ));
    assert!(matches!(
        RepositoryGenerator::new(&engine)
            .generate("New Repository", "Book")
            .await,
        Err(ScaffoldError::InvalidName(_))
    ));
    assert!(!base.exists(), "invalid names must leave no files behind");

    let project_options = ProjectOptions {
        name: "book-api_2",
        project_type: ProjectType::Api,
        with_auth: false,
        with_database: false,
    };
    let project = scaffolder.create(&project_options).await.unwrap();
    assert_eq!(project, base.join("book-api_2"));
    let manifest_path = project.join("Cargo.toml");
    let manifest = fs::read_to_string(&manifest_path).unwrap();
    assert!(manifest.contains(r#"name = "book-api_2""#));
    assert!(fs::read_to_string(project.join(".env"))
        .unwrap()
        .contains("APP_NAME=book-api_2"));

    fs::write(&manifest_path, "user's existing manifest").unwrap();
    assert!(matches!(
        scaffolder.create(&project_options).await,
        Err(ScaffoldError::FileExists(path)) if path == project
    ));
    assert_eq!(
        fs::read_to_string(&manifest_path).unwrap(),
        "user's existing manifest"
    );
}
