//! Operate only on the application's resolved, enabled dependency graph.
//! Package code is never executed to determine resource destinations.
use super::{declarations, dependencies, metadata, Discovery};
use anyhow::{bail, ensure, Context, Result};
use clap::{Args, Subcommand};
use rf_package_dev::{Package, PublishConfig, PublishPlan};
use serde::Serialize;
use std::{
    collections::BTreeSet,
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Subcommand)]
pub enum Vendor {
    /// Publish named resource groups or inspect the publication plan
    Publish(Publish),
}
pub fn vendor(command: Vendor) -> Result<()> {
    super::super::ensure_forge_project()?;
    match command {
        Vendor::Publish(options) => publish(options),
    }
}

#[derive(Args)]
pub struct Make {
    /// Lowercase Cargo name, for example catalog-tools
    name: String,
    /// Local RustForge checkout containing extensions/rf-providers
    #[arg(long)]
    framework_path: Option<PathBuf>,
    /// Also add the library as an offline path dependency
    #[arg(long)]
    install: bool,
}

#[derive(Args)]
pub struct List {
    #[command(flatten)]
    graph: Discovery,
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
pub struct Publish {
    #[command(flatten)]
    graph: Discovery,
    /// Cargo package name or declared provider type
    #[arg(long, visible_alias = "provider", conflicts_with = "all")]
    package: Option<String>,
    /// Select a named file group, repeatable
    #[arg(long, value_delimiter = ',')]
    tag: Vec<String>,
    /// Select all resource packages
    #[arg(long)]
    all: bool,
    /// Replace existing files after making backups
    #[arg(long)]
    force: bool,
    /// Update already published files only
    #[arg(long)]
    existing: bool,
    /// Print the complete file plan without changing application files
    #[arg(long)]
    dry_run: bool,
    #[arg(long)]
    json: bool,
}

#[derive(Serialize)]
struct Installed {
    name: String,
    alias: String,
    version: String,
    providers: Vec<String>,
    tags: Vec<String>,
    #[serde(skip)]
    package: Option<Package>,
}
fn installed(options: &Discovery) -> Result<Vec<Installed>> {
    let graph = metadata(options)?;
    let mut result = vec![];
    for (dependency, alias) in dependencies(&graph)? {
        let providers = declarations(dependency, "providers")?;
        let manifest = dependency.manifest_path.with_file_name("rf-package.toml");
        let package = if manifest.try_exists()? {
            let package = Package::from_manifest(&manifest)?;
            ensure!(
                package.name == dependency.name,
                "resource manifest name does not match {}",
                dependency.name
            );
            Some(package)
        } else {
            None
        };
        if package.is_none() && providers.is_empty() {
            continue;
        }
        let mut tags: Vec<_> = package
            .iter()
            .flat_map(|p| p.tags.keys().cloned())
            .collect();
        tags.sort();
        result.push(Installed {
            name: dependency.name.clone(),
            alias: alias.clone(),
            version: dependency.version.clone(),
            providers,
            tags,
            package,
        });
    }
    Ok(result)
}
pub(super) fn list(options: List) -> Result<()> {
    let packages = installed(&options.graph)?;
    if options.json {
        println!("{}", serde_json::to_string_pretty(&packages)?);
    } else {
        for pkg in packages {
            println!(
                "{} {}  {}  {}",
                pkg.name,
                pkg.version,
                pkg.providers.join(", "),
                pkg.tags.join(", ")
            );
        }
    }
    Ok(())
}
pub(super) fn publish(mut options: Publish) -> Result<()> {
    ensure!(
        options.all || options.package.is_some() || !options.tag.is_empty(),
        "choose --package, --tag or --all"
    );
    if options.dry_run {
        options.graph.locked = true;
    }
    let packages = installed(&options.graph)?;
    let selected: Vec<_> = packages
        .iter()
        .filter(|pkg| {
            options
                .package
                .as_ref()
                .is_none_or(|s| s == &pkg.name || pkg.providers.contains(s))
        })
        .collect();
    if let Some(id) = &options.package {
        ensure!(
            selected.len() == 1,
            "unknown or ambiguous package/provider {id}"
        );
    }
    let config = PublishConfig {
        overwrite: options.force || options.existing,
        ..Default::default()
    };
    let mut plan = PublishPlan::new(".", config)?.existing_only(options.existing);
    let mut found = BTreeSet::new();
    for entry in selected {
        let Some(package) = &entry.package else {
            continue;
        };
        if options.tag.is_empty() {
            for kind in package.groups() {
                plan.add(package, kind)?;
            }
        } else {
            for tag in &options.tag {
                if let Some(group) = package.tags.get(tag) {
                    found.insert(tag);
                    for kind in group {
                        plan.add(package, kind.clone())?;
                    }
                }
            }
        }
    }
    for name in &options.tag {
        ensure!(
            found.contains(name),
            "no selected package declares tag {name}"
        );
    }
    ensure!(plan.entries().len() > 0, "no publishable files matched");
    plan.validate()?;
    if options.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&plan.entries().collect::<Vec<_>>())?
        );
    } else {
        for item in plan.entries() {
            println!("{:?} {} {}", item.action, item.package, item.path.display());
        }
    }
    if options.graph.check {
        ensure!(
            !plan.entries().any(|item| item.changes()),
            "published package files are out of date"
        );
    } else if !options.dry_run {
        plan.apply()?;
    }
    Ok(())
}

pub(super) fn make(options: Make) -> Result<()> {
    let name = options.name;
    ensure!(
        name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
            && !crate::commands::is_windows_device_name(&name),
        "expected a lowercase, portable Cargo package name"
    );
    Package::new(&name).build()?;
    let target = Path::new("packages").join(&name);
    ensure!(!target.try_exists()?, "package already exists");
    let parent = target.parent().context("missing packages folder")?;
    fs::create_dir_all(parent)?;
    ensure!(
        parent.canonicalize()?.parent() == Some(&env::current_dir()?.canonicalize()?)
            && !parent.is_symlink(),
        "packages must be a directory inside the project"
    );
    let pkg = options
        .framework_path
        .or_else(|| env::var_os("RF_FRAMEWORK_PATH").map(PathBuf::from));
    let providers = if let Some(path) = pkg {
        let source = path.join("extensions/rf-providers");
        ensure!(
            source.join("Cargo.toml").is_file(),
            "--framework-path must point to a RustForge checkout"
        );
        let path = source.canonicalize()?;
        let path = path
            .to_str()
            .context("Cargo requires a UTF-8 framework path")?;
        format!("path = {}", toml::Value::String(path.to_string()))
    } else {
        r#"git = "https://github.com/Chregu12/RustForge", tag = "v1.0.0-rc.2""#.to_owned()
    };
    let staging = tempfile::Builder::new()
        .prefix(".forge-package-")
        .tempdir_in(parent)?;
    let files = [
        (
            "Cargo.toml",
            format!(
                r#"[package]
name = "{name}"
edition = "2021"
version = "0.1.0"

[package.metadata.rustforge]
providers = ["Provider"]

[dependencies]
rf-providers = {{ {providers} }}
"#
            ),
        ),
        (
            "src/lib.rs",
            r#"use rf_providers::{async_trait, Application, Result, ServiceProvider};

#[derive(Default)]
pub struct Provider;

#[derive(Debug)]
pub struct Catalog {
    pub name: &'static str,
}

#[async_trait]
impl ServiceProvider for Provider {
    async fn register(&self, app: &mut Application) -> Result<()> {
        app.container().singleton_type(|| Catalog { name: env!("CARGO_PKG_NAME") }).await;
        Ok(())
    }
}
"#
            .to_string(),
        ),
        (
            "rf-package.toml",
            format!(
                r#"name = "{name}"
version = "0.1.0"
configs = ["config/{name}.toml"]
views = ["views"]

[tags]
settings = ["config"]
frontend = ["views", "translations", "public"]
"#
            ),
        ),
        (
            "views/card.html",
            "<article>{{ title }}</article>\n".to_owned(),
        ),
        ("lang/en.json", format!("{{\"title\":\"{name}\"}}\n")),
        ("public/card.css", ".card { display: block; }\n".to_owned()),
    ];
    for (path, body) in files {
        let path = staging.path().join(path);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, body)?;
    }
    fs::create_dir(staging.path().join("config"))?;
    fs::write(
        staging.path().join(format!("config/{name}.toml")),
        "enabled = true\n",
    )?;
    Package::from_manifest(staging.path().join("rf-package.toml"))?;
    fs::rename(staging.path(), &target)?;
    if options.install {
        let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let result = Command::new(cargo)
            .args(["add", "--offline", "--path"])
            .arg(&target)
            .status()?;
        if !result.success() {
            bail!(
                "package created at {} but Cargo could not install it",
                target.display()
            );
        }
    }
    println!("Created {}", target.display());
    Ok(())
}
