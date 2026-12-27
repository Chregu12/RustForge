use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

struct Workspace {
    dir: tempfile::TempDir,
    app: PathBuf,
}

impl Workspace {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("Services Zürich 25%");
        fs::create_dir_all(app.join("src")).unwrap();
        fs::write(app.join("src/main.rs"), "fn main() {}").unwrap();
        Self { dir, app }
    }

    fn package(&self, name: &str, settings: &str, code: &str) {
        let base = self.dir.path().join(name);
        fs::create_dir_all(base.join("src")).unwrap();
        fs::write(
            base.join("Cargo.toml"),
            format!(
                "[workspace]\n[package]\nname = {name:?}\nversion = '0.1.0'\nedition = '2021'\n{settings}\n"
            ),
        )
        .unwrap();
        fs::write(base.join("src/lib.rs"), code).unwrap();
    }

    fn manifest(&self, settings: &str) {
        fs::write(
            self.app.join("Cargo.toml"),
            format!(
                "[workspace]\n[package]\nname = 'shop'\nversion = '0.1.0'\nedition = '2021'\n{settings}\n"
            ),
        )
        .unwrap();
    }

    fn registry(&self) -> PathBuf {
        self.app.join("bootstrap/cache/providers.rs")
    }

    fn forge(&self, args: &[&str], success: bool) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_forge"));
        command
            .args(args)
            .current_dir(&self.app)
            .env("CARGO_TARGET_DIR", self.dir.path().join("target"))
            .env("CARGO_NET_OFFLINE", "true");
        assert_status(&mut command, success)
    }
}

fn assert_status(command: &mut Command, success: bool) -> Output {
    let output = command.output().unwrap();
    assert_eq!(
        output.status.success(),
        success,
        "{command:?}: {}\n{}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

#[test]
fn target_features_aliases_and_exclusions_follow_cargo_resolution() {
    let ws = Workspace::new();
    for name in [
        "test-helper",
        "codegen",
        "indirect",
        "optional",
        "win",
        "excluded",
    ] {
        ws.package(
            name,
            "[package.metadata.rustforge]\nproviders = ['Provider']",
            "",
        );
    }
    ws.package(
        "billing",
        r#"
[package.metadata.rustforge]
providers = ["entry::First", "Second"]
[dependencies]
indirect = { path = "../indirect" }
"#,
        "",
    );
    let manifest = r#"
[package.metadata.rustforge]
dont-discover = ["excluded"]
[dependencies]
vendor-alias = { package = "billing", path = "../billing" }
optional = { path = "../optional", optional = true }
excluded = { path = "../excluded" }
[target.'cfg(windows)'.dependencies]
win = { path = "../win" }
[dev-dependencies]
test-helper = { path = "../test-helper" }
[build-dependencies]
codegen = { path = "../codegen" }
"#;
    ws.manifest(manifest);
    let linux = ["package:discover", "--target", "x86_64-unknown-linux-gnu"];
    let check = [
        "package",
        "discover",
        "--check",
        "--target",
        "x86_64-unknown-linux-gnu",
    ];
    ws.forge(&check, false);
    assert!(!ws.app.join("Cargo.lock").exists());
    assert!(!ws.app.join("bootstrap").exists());

    ws.forge(&linux, true);
    let registry = ws.registry();
    let first = fs::read_to_string(&registry).unwrap();
    assert_eq!(first.matches(".provider(").count(), 2, "{first}");
    assert!(
        first.find("::vendor_alias::entry::First").unwrap()
            < first.find("::vendor_alias::Second").unwrap()
    );
    assert!(!first.contains("Zürich"));
    let original = fs::metadata(&registry).unwrap().modified().unwrap();
    ws.forge(&check, true);
    ws.forge(&linux, true);
    assert_eq!(
        fs::metadata(&registry).unwrap().modified().unwrap(),
        original
    );

    let crlf = first.replace('\n', "\r\n");
    fs::write(&registry, &crlf).unwrap();
    ws.forge(&check, true);
    ws.forge(&linux, true);
    assert_eq!(fs::read_to_string(&registry).unwrap(), crlf);

    let win = [
        "package:discover",
        "--locked",
        "--target",
        "x86_64-pc-windows-msvc",
        "--features",
        "optional",
    ];
    ws.forge(&win, true);
    let second = fs::read_to_string(&registry).unwrap();
    assert_eq!(second.matches(".provider(").count(), 4, "{second}");
    assert!(second.contains("::win::Provider"));
    assert!(second.contains("::optional::Provider"));
    ws.forge(&check, false);
    assert_eq!(fs::read_to_string(&registry).unwrap(), second);

    ws.manifest(&manifest.replace("[\"excluded\"]", "[\"*\"]"));
    ws.forge(&linux, true);
    assert!(fs::read_to_string(&registry)
        .unwrap()
        .ends_with("::core::convert::identity\n"));
    ws.forge(&check, true);
}

#[test]
fn configured_target_env_and_explicit_target_have_cargo_precedence() {
    let ws = Workspace::new();
    ws.package(
        "win",
        "[package.metadata.rustforge]\nproviders = ['Provider']",
        "",
    );
    ws.manifest("[target.'cfg(windows)'.dependencies]\nwin = { path = '../win' }");
    let config = ws.dir.path().join(".cargo");
    fs::create_dir(&config).unwrap();
    let config = config.join("config.toml");
    fs::write(&config, "[build]\ntarget = 'x86_64-pc-windows-msvc'\n").unwrap();
    let mut forge = Command::new(env!("CARGO_BIN_EXE_forge"));
    forge
        .current_dir(&ws.app)
        .env_remove("CARGO_BUILD_TARGET")
        .env("CARGO_TARGET_DIR", ws.dir.path().join("target"))
        .env("CARGO_NET_OFFLINE", "true")
        .arg("package:discover");
    let registry = || fs::read_to_string(ws.registry()).unwrap();
    assert_status(&mut forge, true);
    assert!(registry().contains("::win::Provider"));
    fs::write(
        &config,
        "[build]\ntarget = ['x86_64-pc-windows-msvc', 'x86_64-unknown-linux-gnu']\n",
    )
    .unwrap();
    assert_status(&mut forge, false);
    assert!(registry().contains("::win::Provider"));
    forge.env("CARGO_BUILD_TARGET", "x86_64-unknown-linux-gnu");
    assert_status(&mut forge, true);
    assert!(!registry().contains("::win::Provider"));
    assert_status(forge.args(["--target", "x86_64-pc-windows-msvc"]), true);
    assert!(registry().contains("::win::Provider"));
}

#[test]
fn malformed_providers_and_unmanaged_output_fail_without_changing_the_registry() {
    let ws = Workspace::new();
    ws.manifest("[dependencies]\nplugin = { path = '../plugin' }");
    let args = ["package:discover"];
    let provider = |decl: &str| {
        ws.package(
            "plugin",
            &format!("[package.metadata.rustforge]\nproviders = {decl}"),
            "",
        );
    };
    provider("['Service']");
    ws.forge(&args, true);
    let registry = ws.registry();
    let original = fs::read(&registry).unwrap();
    for spec in [
        "4",
        "['Type', 'Type']",
        "['self::Type']",
        "['T::']",
        "['T); fn main() {} //']",
    ] {
        provider(spec);
        ws.forge(&args, false);
        assert_eq!(fs::read(&registry).unwrap(), original);
    }
    provider("['NewService']");
    fs::write(&registry, "custom code").unwrap();
    ws.forge(&args, false);
    assert_eq!(fs::read_to_string(&registry).unwrap(), "custom code");
}

#[cfg(unix)]
#[test]
fn discovery_does_not_follow_cache_symlinks() {
    let ws = Workspace::new();
    ws.manifest("");
    let outside = ws.dir.path().join("external");
    fs::create_dir_all(outside.join("cache")).unwrap();
    std::os::unix::fs::symlink(&outside, ws.app.join("bootstrap")).unwrap();
    ws.forge(&["package:discover"], false);
    assert!(!outside.join("cache/providers.rs").exists());
}

#[test]
#[ignore = "compiles an independent application and its package offline"]
fn discovered_providers_boot_and_resolve_lazily_in_a_real_application() {
    let ws = Workspace::new();
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let providers = root.join("extensions/rf-providers");
    let common = format!(
        "[dependencies]\nrf-providers = {{path = {}}}\n",
        toml::Value::String(providers.to_str().unwrap().to_owned())
    );
    ws.package(
        "billing",
        &format!(
            r#"
[package.metadata.rustforge]
providers = ["Eager", "nested::Lazy"]
{common}
"#
        ),
        r#"
use rf_providers::{async_trait, Application, ServiceProvider, Result};
#[derive(Default)]
pub struct Eager;
#[async_trait]
impl ServiceProvider for Eager {
    async fn register(&self, app: &mut Application) -> Result<()> {
        app.container().singleton_type(|| 41i32).await;
        Ok(())
    }

    async fn boot(&self, app: &Application) -> Result<()> {
        assert_eq!(*app.container().make_type::<i32>().await.unwrap(), 41);
        Ok(())
    }
}
pub mod nested {
    use super::*;
    #[derive(Default)]
    pub struct Lazy;
    #[async_trait]
    impl ServiceProvider for Lazy {
        fn provides(&self) -> Vec<&'static str> { vec!["answer"] }
        async fn register(&self, app: &mut Application) -> Result<()> {
            let base = *app.container().make_type::<i32>().await.unwrap();
            app.singleton("answer", move || Box::new(base + 1)).await;
            Ok(())
        }
    }
}
"#,
    );
    ws.manifest(&format!(
        r#"
[package.metadata.rustforge]
console-runner = 1
discover-providers = true
{common}
gateway = {{ package = "billing", path = "../billing" }}
tokio = {{ version = "1", features = ["macros", "rt"] }}
"#
    ));
    fs::copy(root.join("Cargo.lock"), ws.app.join("Cargo.lock")).unwrap();
    fs::write(
        ws.app.join("src/main.rs"),
        r#"
use rf_providers::{discover_packages, Application};
#[tokio::main(flavor = "current_thread")]
async fn main() {
    let app = discover_packages!(Application::new()).boot().await.unwrap();
    let n = app.make("answer").await.unwrap();
    assert_eq!(*n.downcast_ref::<i32>().unwrap(), 42);
    println!("answer is 42");
}
"#,
    )
    .unwrap();
    let result = ws.forge(&["optimize"], true);
    assert!(String::from_utf8_lossy(&result.stdout).contains("answer is 42"));
    ws.forge(&["package:discover", "--check"], true);
}

#[test]
#[ignore = "compiles and installs a generated package into a clean Cargo project"]
fn generated_provider_and_resource_groups_work_in_an_application() {
    let ws = Workspace::new();
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap();
    let path = toml::Value::String(
        root.join("extensions/rf-providers")
            .to_string_lossy()
            .into_owned(),
    );
    ws.manifest(&format!(
        r#"
[package.metadata.rustforge]
console-runner = 1
discover-providers = true

[dependencies]
rf-providers = {{ path = {path} }}
tokio = {{ version = "1", features = ["macros", "rt"] }}
"#
    ));
    fs::copy(root.join("Cargo.lock"), ws.app.join("Cargo.lock")).unwrap();
    ws.forge(
        &[
            "package:make",
            "catalog-tools",
            "--framework-path",
            root.to_str().unwrap(),
            "--install",
        ],
        true,
    );
    ws.forge(&["package:make", "catalog-tools"], false);
    ws.forge(&["package:make", "../outside"], false);
    ws.forge(&["package:discover"], true);
    let report = ws.forge(&["package:list", "--json", "--locked"], true);
    let installed: serde_json::Value = serde_json::from_slice(&report.stdout).unwrap();
    assert_eq!(installed[0]["name"], "catalog-tools");
    assert_eq!(
        installed[0]["tags"],
        serde_json::json!(["frontend", "settings"])
    );
    let config = ws.app.join("config/catalog-tools.toml");
    let dry = ws.forge(
        &[
            "vendor:publish",
            "--package",
            "catalog-tools",
            "--tag",
            "settings",
            "--dry-run",
            "--json",
        ],
        true,
    );
    let plan: serde_json::Value = serde_json::from_slice(&dry.stdout).unwrap();
    assert_eq!(plan.as_array().unwrap().len(), 1);
    assert_eq!(plan[0]["action"], "create");
    assert!(!config.exists());
    ws.forge(&["vendor:publish", "--tag", "settings", "--check"], false);
    ws.forge(
        &[
            "vendor:publish",
            "--tag",
            "settings",
            "--tag",
            "no-such-tag",
        ],
        false,
    );
    assert!(!config.exists());
    ws.forge(&["package:publish", "--tag", "settings"], true);
    ws.forge(&["vendor:publish", "--tag", "settings", "--check"], true);
    let css = ws.app.join("public/vendor/catalog-tools/card.css");
    assert!(!css.exists());
    fs::write(&config, "enabled = false\n").unwrap();
    ws.forge(&["vendor:publish", "--all", "--existing"], true);
    assert!(!css.exists());
    assert_eq!(fs::read_to_string(&config).unwrap(), "enabled = true\n");
    assert_eq!(
        fs::read_to_string(config.with_extension("toml.bak")).unwrap(),
        "enabled = false\n"
    );
    ws.forge(
        &[
            "vendor:publish",
            "--provider",
            "Provider",
            "--tag",
            "frontend",
        ],
        true,
    );
    assert!(css.exists());
    fs::write(
        ws.app.join("src/main.rs"),
        r#"
use rf_providers::{discover_packages, Application};
#[tokio::main(flavor="current_thread")]
async fn main() {
    let app=discover_packages!(Application::new()).boot().await.unwrap();
    let service=app.container().make_type::<catalog_tools::Catalog>().await.unwrap();
    assert_eq!(service.name,"catalog-tools");
    println!("booted {}",service.name);
}
"#,
    )
    .unwrap();
    let run = ws.forge(&["optimize"], true);
    assert!(String::from_utf8_lossy(&run.stdout).contains("booted catalog-tools"));
}
