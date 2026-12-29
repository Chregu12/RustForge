use rf_breeze::{BreezeScaffold, ClientFrontend, InstallOptions};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

#[tokio::test]
#[ignore = "requires RF_BREEZE_CHROMEDRIVER, locally installed Chrome, and Python 3"]
async fn generated_starter_authenticates_in_headless_chrome() {
    verify_browser(Frontend::Plain).await;
}

#[tokio::test]
#[ignore = "requires Chrome, ChromeDriver, Python 3, a local npm CLI and cached npm packages"]
async fn generated_vite_starter_serves_production_assets_in_headless_chrome() {
    verify_browser(Frontend::Vite).await;
}

#[tokio::test]
#[ignore = "requires Chrome, ChromeDriver, Python 3, a local npm CLI and cached npm packages"]
async fn generated_inertia_starters_navigate_in_headless_chrome() {
    for stack in [
        ClientFrontend::React,
        ClientFrontend::Vue,
        ClientFrontend::Svelte,
    ] {
        verify_browser(Frontend::Inertia(stack)).await;
    }
}

#[derive(Clone, Copy)]
enum Frontend {
    Plain,
    Vite,
    Inertia(ClientFrontend),
}

impl Frontend {
    fn mode(self) -> &'static str {
        match self {
            Self::Plain => "plain",
            Self::Vite => "vite",
            Self::Inertia(ClientFrontend::React) => "react",
            Self::Inertia(ClientFrontend::Vue) => "vue",
            Self::Inertia(ClientFrontend::Svelte) => "svelte",
        }
    }
}

async fn verify_browser(frontend: Frontend) {
    let driver = PathBuf::from(
        std::env::var_os("RF_BREEZE_CHROMEDRIVER").expect("set RF_BREEZE_CHROMEDRIVER"),
    )
    .canonicalize()
    .expect("locate the locally installed ChromeDriver");
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR"));
    let auth = workspace.parent().unwrap().join("rf-auth-scaffolding");
    let auth = serde_json::to_string(&auth).unwrap();
    let mut frontend_dependencies = String::new();
    let local_dependency = |name: &str| {
        let path = workspace.parent().unwrap().join(name);
        format!(
            "{name} = {{ path = {} }}\n",
            serde_json::to_string(&path).unwrap()
        )
    };
    if !matches!(frontend, Frontend::Plain) {
        frontend_dependencies.push_str(&local_dependency("rf-vite"));
    }
    if matches!(frontend, Frontend::Inertia(_)) {
        let inertia = workspace.parent().unwrap().join("rf-inertia");
        frontend_dependencies.push_str(&format!(
            "rf-inertia = {{ path = {}, features = [\"ssr\"] }}\n",
            serde_json::to_string(&inertia).unwrap()
        ));
    }
    let project = tempfile::Builder::new()
        .prefix("breeze browser ż-")
        .tempdir()
        .unwrap();
    let options = InstallOptions {
        with_password_reset: false,
        with_email_verification: false,
        with_api: false,
        output_dir: None,
    };
    let scaffold = BreezeScaffold::new(project.path()).unwrap();
    scaffold.install(&options).await.unwrap();
    assert!(!project.path().join("package.json").exists());
    assert!(!project.path().join("src/breeze_frontend.rs").exists());
    let (module, mount) = match frontend {
        Frontend::Plain => ("", "let app = routes::auth::auth_routes(state);"),
        Frontend::Vite => {
            scaffold.install_frontend(&options).await.unwrap();
            scaffold.install_frontend(&options).await.unwrap();
            build_frontend(project.path(), false);
            (
                "mod breeze_frontend;",
                r#"let app = breeze_frontend::mount(
                routes::auth::auth_routes(state), "public/build"
            ).await.expect("load the generated Vite production manifest and assets");"#,
            )
        }
        Frontend::Inertia(stack) => {
            scaffold
                .install_client_frontend(&options, stack)
                .await
                .unwrap();
            scaffold
                .install_client_frontend(&options, stack)
                .await
                .unwrap();
            build_frontend(project.path(), true);
            (
                "mod breeze_client;",
                r#"let ssr = rf_inertia::ssr::SsrConfig::from_env();
                let app = breeze_client::mount_with_ssr(state, "public/build", ssr)
                .await.expect("load the generated Inertia production manifest and assets");"#,
            )
        }
    };
    let source = project.path().join("src");
    fs::write(
        source.join("main.rs"),
        include_str!("fixtures/browser_site.rs.in")
            .replace("__FRONTEND_MODULE__", module)
            .replace("__FRONTEND_MOUNT__", mount),
    )
    .unwrap();
    let overrides = transport_patches::section();
    fs::write(
        project.path().join("Cargo.toml"),
        format!(
            r#"[package]
name = "generated-breeze-browser"
version = "0.1.0"
edition = "2021"

[workspace]
{overrides}

[dependencies]
axum = "0.8"
rf-auth-scaffolding = {{ path = {auth}, default-features = false, features = ["sqlite"] }}
{frontend_dependencies}
tokio = {{ version = "1", features = ["macros", "net", "rt-multi-thread"] }}
"#
        ),
    )
    .unwrap();
    fs::copy(
        workspace.join("../../Cargo.lock"),
        project.path().join("Cargo.lock"),
    )
    .unwrap();

    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let target = std::env::var_os("RF_BREEZE_GENERATED_TARGET")
        .map(PathBuf::from)
        .unwrap_or_else(|| project.path().join("target"));
    let build = Command::new(cargo)
        .current_dir(project.path())
        .env("CARGO_TARGET_DIR", target)
        .args(["build", "--offline", "-j", "1", "--message-format=json"])
        .output()
        .expect("build the standalone generated starter");
    if !build.status.success() {
        for line in String::from_utf8_lossy(&build.stdout).lines() {
            if let Ok(message) = serde_json::from_str::<serde_json::Value>(line) {
                if let Some(diagnostic) = message["message"]["rendered"].as_str() {
                    eprint!("{diagnostic}");
                }
            }
        }
        panic!(
            "generated starter failed to build: {}",
            String::from_utf8_lossy(&build.stderr)
        );
    }
    let app = String::from_utf8_lossy(&build.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|entry| {
            entry["reason"] == "compiler-artifact"
                && entry["target"]["name"] == "generated-breeze-browser"
        })
        .find_map(|entry| entry["executable"].as_str().map(PathBuf::from))
        .expect("Cargo reported the generated server executable");
    let python = std::env::var_os("RF_BREEZE_PYTHON").unwrap_or_else(|| {
        if cfg!(windows) {
            "python".into()
        } else {
            "python3".into()
        }
    });
    let result = Command::new(python)
        .current_dir(project.path())
        .arg(workspace.join("tests/fixtures/browser_workflow.py"))
        .arg(app)
        .arg(driver)
        .arg(frontend.mode())
        .status()
        .expect("start the Python WebDriver workflow");
    assert!(
        result.success(),
        "the {} Breeze browser workflow failed",
        frontend.mode()
    );
}

fn build_frontend(project: &Path, build_ssr: bool) {
    let npm = PathBuf::from(std::env::var_os("RF_BREEZE_NPM_CLI").expect("set RF_BREEZE_NPM_CLI"))
        .canonicalize()
        .expect("locate the local npm-cli.js");
    let run_npm = |args: &[&str]| {
        let status = Command::new("node")
            .arg(&npm)
            .args(args)
            .env("npm_config_offline", "true")
            .env("npm_config_audit", "false")
            .env("npm_config_fund", "false")
            .current_dir(project)
            .status()
            .expect("run the local npm CLI and Vite");
        assert!(status.success(), "npm {args:?} failed");
    };
    run_npm(&[
        "ci",
        "--offline",
        "--ignore-scripts",
        "--no-audit",
        "--no-fund",
    ]);
    run_npm(&["run", "build"]);
    let manifest = project.join("public/build/.vite/manifest.json");
    let first_build = fs::read(&manifest).unwrap();
    run_npm(&["run", "build"]);
    assert_eq!(
        first_build,
        fs::read(manifest).unwrap(),
        "manifest build changed"
    );
    if build_ssr {
        run_npm(&["run", "build:ssr"]);
        assert!(project.join("bootstrap/ssr/ssr.js").is_file());
    }
    fs::remove_dir_all(project.join("node_modules")).unwrap();
}

#[path = "../../../tests/transport_patches.rs"]
mod transport_patches;
