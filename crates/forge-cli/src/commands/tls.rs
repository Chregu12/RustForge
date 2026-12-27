//! Cargo only applies `[patch]` at the root. Migrate an existing application
//! without changing its package, features, unrelated overrides or lock file.
use super::new::{resolve_framework, transport_patches};
use anyhow::{ensure, Context, Result};
use clap::Args;
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::Command,
};
use toml_edit::{DocumentMut, Item, Table};

#[derive(clap::Subcommand, Debug)]
pub enum TlsCommands {
    /// Install or verify RustForge ML-KEM database drivers
    Install(Install),
}

#[derive(Args, Debug)]
pub struct Install {
    /// Checkout providing both the framework and its database drivers
    #[arg(long)]
    framework_path: Option<PathBuf>,
    /// A workspace or member manifest (defaults to Cargo's current project)
    #[arg(long)]
    manifest_path: Option<PathBuf>,
    /// Verify the manifest and actual locked resolution without changing files
    #[arg(long, conflicts_with = "dry_run")]
    check: bool,
    /// Print missing driver names without writing the manifest
    #[arg(long)]
    dry_run: bool,
}

fn cargo() -> Command {
    Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
}

fn workspace_manifest(path: Option<&Path>) -> Result<PathBuf> {
    let mut locate = cargo();
    locate.args(["locate-project", "--workspace", "--message-format", "plain"]);
    if let Some(path) = path {
        locate.arg("--manifest-path").arg(path);
    }
    let location = locate.output()?;
    ensure!(
        location.status.success(),
        "Cargo could not locate the workspace root"
    );
    let path = PathBuf::from(String::from_utf8(location.stdout)?.trim_end());
    ensure!(
        path.is_absolute()
            && path.file_name().is_some_and(|n| n == "Cargo.toml")
            && path.symlink_metadata()?.is_file(),
        "Expected a regular workspace Cargo.toml"
    );
    Ok(path)
}

fn nested<'a>(parent: &'a mut Table, key: &str) -> Result<&'a mut Table> {
    let item = parent.entry(key).or_insert_with(|| {
        let mut table = Table::new();
        table.set_implicit(true);
        Item::Table(table)
    });
    item.as_table_mut()
        .with_context(|| format!("Expected a table for {key}"))
}

fn patch_manifest(
    base: &Path,
    text: &str,
    proposed: &DocumentMut,
) -> Result<(String, Vec<String>)> {
    let mut manifest = text
        .parse::<DocumentMut>()
        .map_err(|_| anyhow::anyhow!("Invalid Cargo.toml"))?;
    let target = nested(nested(manifest.as_table_mut(), "patch")?, "crates-io")?;
    let mut missing = vec![];
    for (name, entry) in proposed["patch"]["crates-io"]
        .as_table()
        .context("Invalid driver list")?
    {
        if let Some((alias, _)) = target.iter().find(|(other, config)| {
            *other != name && config.get("package").and_then(Item::as_str) == Some(name)
        }) {
            anyhow::bail!("Conflicting override for {name} under alias {alias}");
        }
        if let Some(existing) = target.get(name) {
            let path = existing
                .get("path")
                .and_then(Item::as_str)
                .with_context(|| format!("Conflicting override for {name}"))?;
            let wanted = Path::new(entry["path"].as_str().context("Missing driver path")?);
            ensure!(
                base.join(path).canonicalize().ok().as_deref()
                    == Some(wanted.canonicalize()?.as_path())
                    && existing
                        .as_table_like()
                        .is_some_and(|values| values.len() == 1),
                "Conflicting override for {name}. Review the existing entry before changing it."
            );
        } else {
            target.insert(name, entry.clone());
            missing.push(name.to_owned());
        }
    }
    if missing.is_empty() {
        return Ok((text.to_owned(), missing));
    }
    let rendered = manifest.to_string();
    let updated = if text.contains("\r\n") {
        rendered.replace("\r\n", "\n").replace('\n', "\r\n")
    } else {
        rendered
    };
    Ok((updated, missing))
}

fn verify_resolved(path: &Path, proposed: &DocumentMut, framework: &Path) -> Result<Vec<String>> {
    let result = cargo()
        .args([
            "metadata",
            "--locked",
            "--offline",
            "--all-features",
            "--format-version",
            "1",
            "--manifest-path",
        ])
        .arg(path)
        .output()?;
    ensure!(
        result.status.success(),
        "Cargo could not verify the locked graph. Run cargo fetch --locked and build the project first."
    );
    let data: serde_json::Value = serde_json::from_slice(&result.stdout)?;
    let drivers = proposed["patch"]["crates-io"]
        .as_table()
        .context("Invalid driver list")?;
    let transport = framework.with_file_name("rf-tls").join("Cargo.toml");
    let mut transport_found = false;
    let mut active = vec![];
    for package in data["packages"]
        .as_array()
        .context("Invalid Cargo metadata")?
    {
        let name = package["name"].as_str().context("Missing package name")?;
        if name == "rf-tls" {
            let selected = Path::new(
                package["manifest_path"]
                    .as_str()
                    .context("Missing manifest path")?,
            );
            ensure!(
                selected.canonicalize()? == transport.canonicalize()?,
                "Cargo resolved rf-tls outside the selected checkout."
            );
            transport_found = true;
        }
        if let Some(driver) = drivers.get(name) {
            active.push(name.to_string());
            let selected = Path::new(
                package["manifest_path"]
                    .as_str()
                    .context("Missing manifest path")?,
            );
            let expected = Path::new(driver["path"].as_str().context("Missing driver path")?)
                .join("Cargo.toml");
            ensure!(
                selected.canonicalize()? == expected.canonicalize()?,
                "Cargo resolved a different {name}. Check versions and lock file."
            );
        }
    }
    ensure!(
        transport_found,
        "The locked graph has no rf-tls package. Update your RustForge dependencies first."
    );
    active.sort();
    active.dedup();
    Ok(active)
}

pub fn run(options: Install) -> Result<()> {
    let path = workspace_manifest(options.manifest_path.as_deref())?;
    let directory = path.parent().context("Missing manifest directory")?;
    let framework = options
        .framework_path
        .or_else(|| std::env::var_os("RF_FRAMEWORK_PATH").map(PathBuf::from))
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."));
    let package = resolve_framework(&framework)?;
    let proposed = transport_patches(&package)?.parse::<DocumentMut>()?;
    let before = fs::read_to_string(&path)?;
    let (updated, names) = patch_manifest(directory, &before, &proposed)?;
    if options.check {
        ensure!(
            names.is_empty(),
            "Missing Cargo overrides for {}",
            names.join(", ")
        );
        let active = verify_resolved(&path, &proposed, &package)?;
        println!("Verified RustForge ML-KEM driver paths and locked dependencies.");
        if active.is_empty() {
            println!("No patched database driver is active in this graph.");
        } else {
            println!("Resolved drivers: {}", active.join(", "));
        }
    } else if names.is_empty() {
        println!("All driver paths are already installed.");
    } else if options.dry_run {
        println!("Would add {} to {}", names.join(", "), path.display());
    } else {
        let mut draft = tempfile::NamedTempFile::new_in(directory)?;
        draft.write_all(updated.as_bytes())?;
        draft
            .as_file()
            .set_permissions(fs::metadata(&path)?.permissions())?;
        draft.as_file().sync_all()?;
        ensure!(
            path.symlink_metadata()?.is_file() && fs::read_to_string(&path)? == before,
            "The workspace manifest changed during installation."
        );
        draft.persist(&path)?;
        println!("Installed {} in {}", names.join(", "), path.display());
        println!("Run cargo build, review Cargo.lock, then run forge tls:install --check.");
    }
    Ok(())
}
