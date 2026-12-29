use anyhow::{Context, Result};
use inflector::Inflector;
use std::{
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read, Write},
    path::Path,
};

use super::{generated_source_path, module_declarations, validate_name};
use crate::commands::ensure_forge_project;

const MANIFEST: &str = "Cargo.toml";
const INDEX: &str = "src/resources/mod.rs";

pub fn resource(name: &str, with_collection: bool) -> Result<()> {
    ensure_forge_project()?;
    validate_name(name)?;
    let normalized = name.to_pascal_case();
    let base = normalized.strip_suffix("Resource").unwrap_or(&normalized);
    anyhow::ensure!(
        !base.is_empty(),
        "Supply a resource name before the Resource suffix"
    );
    let kind = base.to_snake_case().to_plural().replace('_', "-");
    let resource = format!("{base}Resource");
    let module = resource.to_snake_case();
    let resource_path = generated_source_path("src/resources", &module)?;
    let content = include_str!("../templates/make/json_api_resource.rs.in")
        .replace("@RESOURCE@", &resource)
        .replace("@TYPE@", &kind);
    let mut files = vec![(resource_path, module.clone(), resource.clone(), content)];
    if with_collection {
        let collection = format!("{base}Collection");
        let collection_module = collection.to_snake_case();
        files.push((
            generated_source_path("src/resources", &collection_module)?,
            collection_module,
            collection.clone(),
            include_str!("../templates/make/json_api_collection.rs.in")
                .replace("@RESOURCE@", &resource)
                .replace("@RESOURCE_MODULE@", &module)
                .replace("@COLLECTION@", &collection),
        ));
    }

    ensure_project_path("src", true)?;
    ensure_project_path("src/resources", true)?;
    ensure_project_path(INDEX, false)?;
    const FLAT_INDEX: &str = "src/resources.rs";
    ensure_project_path(FLAT_INDEX, false)?;
    let index_path = if Path::new(FLAT_INDEX).exists() {
        anyhow::ensure!(
            !Path::new(INDEX).exists(),
            "resources module has two entry points"
        );
        FLAT_INDEX
    } else {
        INDEX
    };
    ensure_project_path(MANIFEST, false)?;
    let mut manifest = OpenOptions::new().read(true).append(true).open(MANIFEST)?;
    manifest
        .lock()
        .context("could not lock the application manifest")?;
    let mut original = String::new();
    manifest.read_to_string(&mut original)?;
    let dependency = dependency_addition(&original)?;
    for (path, _, _, _) in &files {
        // Rust permits either foo.rs or foo/mod.rs for a module. The JSON:API
        // generator must leave an existing directory-based module alone too.
        for candidate in [
            Path::new(path).to_owned(),
            Path::new(path).with_extension(""),
        ] {
            match fs::symlink_metadata(&candidate) {
                Ok(_) => anyhow::bail!("Resource already exists: {}", candidate.display()),
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
    }

    fs::create_dir_all("src/resources")?;
    let mut index = OpenOptions::new()
        .read(true)
        .append(true)
        .create(true)
        .open(index_path)?;
    let mut existing_modules = String::new();
    index.read_to_string(&mut existing_modules)?;
    let declarations: Vec<_> = files
        .iter()
        .flat_map(|(_, module, name, _)| module_declarations(&existing_modules, module, Some(name)))
        .collect();

    let mut created = Vec::new();
    let result = (|| {
        for (path, _, _, body) in &files {
            let mut file = OpenOptions::new().create_new(true).write(true).open(path)?;
            created.push(path);
            file.write_all(body.as_bytes())?;
        }
        append(
            &mut manifest,
            &original,
            dependency.as_deref().unwrap_or_default(),
        )?;
        if !declarations.is_empty() {
            let separator = if existing_modules.is_empty() || existing_modules.ends_with('\n') {
                ""
            } else {
                "\n"
            };
            let lines = format!("{separator}{}\n", declarations.join("\n"));
            if let Err(error) = append(&mut index, &existing_modules, &lines) {
                if dependency.is_some() {
                    manifest.set_len(original.len() as u64)?;
                }
                return Err(error);
            }
        }
        Ok(())
    })();
    if result.is_err() {
        for path in created {
            fs::remove_file(path)
                .with_context(|| format!("could not remove partially generated file {path}"))?;
        }
    }
    result?;

    for (path, _, _, _) in &files {
        println!("Created: {path}");
    }
    if dependency.is_some() {
        println!("Added local rf-api-resources dependency to Cargo.toml");
    }
    Ok(())
}

fn ensure_project_path(path: &str, directory: bool) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            anyhow::ensure!(
                if directory {
                    metadata.is_dir()
                } else {
                    metadata.is_file()
                },
                "{path} must be a regular project {}",
                if directory { "directory" } else { "file" },
            );
            Ok(())
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn append(file: &mut File, previous: &str, addition: &str) -> Result<()> {
    if let Err(error) = file.write_all(addition.as_bytes()) {
        file.set_len(previous.len() as u64)?;
        return Err(error.into());
    }
    Ok(())
}

fn dependency_addition(original: &str) -> Result<Option<String>> {
    let manifest: toml::Table =
        toml::from_str(original).context("invalid application Cargo.toml")?;
    let dependencies = manifest.get("dependencies").and_then(toml::Value::as_table);
    if let Some(existing) = dependencies.and_then(|deps| deps.get("rf-api-resources")) {
        anyhow::ensure!(
            existing
                .get("package")
                .is_none_or(|package| package.as_str() == Some("rf-api-resources")),
            "the existing rf-api-resources dependency names a different package",
        );
        return Ok(None);
    }
    let path = dependencies
        .and_then(|deps| deps.get("rf"))
        .and_then(|rf| rf.get("path"))
        .and_then(toml::Value::as_str)
        .context("add a compatible rf-api-resources dependency or use a starter created with --framework-path")?;
    let rf = Path::new(path)
        .canonicalize()
        .context("resolve the local rf dependency")?;
    anyhow::ensure!(
        rf.ends_with("crates/rf"),
        "the local rf dependency must point to crates/rf in a RustForge checkout",
    );
    let package = rf
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("extensions/rf-api-resources");
    let package_manifest: toml::Table = toml::from_str(
        &fs::read_to_string(package.join("Cargo.toml")).context("locate local rf-api-resources")?,
    )?;
    anyhow::ensure!(
        package_manifest
            .get("package")
            .and_then(|package| package.get("name"))
            .and_then(toml::Value::as_str)
            == Some("rf-api-resources"),
        "the local dependency is not the rf-api-resources package",
    );
    let addition = format!(
        "\n\n[dependencies.rf-api-resources]\npath = {}\n",
        toml::Value::String(
            package
                .to_str()
                .context("rf-api-resources path must be UTF-8")?
                .to_owned()
        ),
    );
    // Parse the same append we are about to write. For example, TOML does
    // not allow extending an inline [dependencies] table this way.
    toml::from_str::<toml::Table>(&format!("{original}{addition}"))
        .context("add rf-api-resources to Cargo.toml directly before generating")?;
    Ok(Some(addition))
}
