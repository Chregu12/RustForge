//! Relocatable package manifests and application-first resource lookup.
use crate::{AssetType, Package, PackageError, PackageResult};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::HashMap,
    fs,
    path::{Component, Path, PathBuf},
};

pub(crate) fn invalid(message: impl Into<String>) -> PackageError {
    PackageError::PublishError(message.into())
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Category {
    Name(String),
    Typed(AssetType),
}
impl Category {
    fn parse(self) -> AssetType {
        match self {
            Self::Typed(value) => value,
            Self::Name(name) => match name.to_ascii_lowercase().as_str() {
                "config" => AssetType::Config,
                "migrations" => AssetType::Migrations,
                "views" => AssetType::Views,
                "public" => AssetType::Public,
                "translations" | "lang" => AssetType::Translations,
                _ => AssetType::Custom(name),
            },
        }
    }
}
#[derive(Deserialize)]
struct Manifest {
    name: String,
    description: Option<String>,
    author: Option<String>,
    version: Option<String>,
    #[serde(default, alias = "config")]
    configs: Vec<PathBuf>,
    #[serde(default)]
    migrations: Vec<PathBuf>,
    #[serde(default)]
    views: Vec<PathBuf>,
    #[serde(default)]
    assets: HashMap<String, PathBuf>,
    #[serde(default)]
    tags: HashMap<String, Vec<Category>>,
}

pub(crate) fn regular_child(path: &Path) -> PackageResult<()> {
    if path.as_os_str().is_empty()
        || path
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(invalid("asset paths must be relative to their root"));
    }
    for name in path.iter() {
        let text = name
            .to_str()
            .ok_or_else(|| invalid("asset names must be UTF-8"))?;
        let base = text
            .split('.')
            .next()
            .unwrap_or_default()
            .trim_end()
            .to_ascii_uppercase();
        let device = matches!(
            base.as_str(),
            "CON" | "NUL" | "PRN" | "AUX" | "CONIN$" | "CONOUT$"
        ) || base
            .strip_prefix("COM")
            .or_else(|| base.strip_prefix("LPT"))
            .is_some_and(|n| {
                matches!(
                    n,
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            });
        if text.contains(['\\', ':', '*', '?', '"', '<', '>', '|'])
            || text.chars().any(char::is_control)
            || text.ends_with([' ', '.'])
            || device
            || matches!(base.as_str(), ".GIT")
            || matches!(
                text.to_ascii_lowercase().as_str(),
                ".git" | ".cargo" | ".rustforge" | ".env"
            )
            || text.to_ascii_lowercase().starts_with(".env.")
        {
            return Err(invalid(format!("invalid or reserved asset name {text:?}")));
        }
    }
    Ok(())
}
pub(crate) fn linked(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return true;
        }
    }
    metadata.file_type().is_symlink()
}

/// Reject links throughout the portion controlled by the manifest.
pub(crate) fn below(root: &Path, relative: &Path) -> PackageResult<PathBuf> {
    regular_child(relative)?;
    let mut result = root.to_path_buf();
    for part in relative.iter() {
        result.push(part);
        match fs::symlink_metadata(&result) {
            Ok(info) if linked(&info) => {
                return Err(invalid(format!("linked asset path {}", result.display())))
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(result)
}
pub(crate) fn contents(path: &Path) -> PackageResult<String> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() || linked(&meta) || meta.len() > 8 * 1024 * 1024 {
        return Err(invalid("expected a regular resource of at most 8 MiB"));
    }
    Ok(fs::read_to_string(path)?)
}
fn json_or_toml(path: &Path) -> PackageResult<Value> {
    let text = contents(path)?;
    match path.extension().and_then(|e| e.to_str()) {
        Some("json") => serde_json::from_str(&text).map_err(|_| invalid("invalid JSON resource")),
        Some("toml") => toml::from_str(&text).map_err(|_| invalid("invalid TOML resource")),
        _ => Err(invalid("expected a JSON or TOML resource")),
    }
}

impl Package {
    /// Resolve every declared asset against the manifest's own directory.
    /// A serialized base_path can never redirect discovery elsewhere.
    pub fn from_manifest(file: impl AsRef<Path>) -> PackageResult<Self> {
        let path = file.as_ref();
        let raw = contents(path)?;
        let manifest: Manifest = toml::from_str(&raw).map_err(|e| {
            invalid(format!(
                "invalid package manifest {} at {:?}",
                path.display(),
                e.span()
            ))
        })?;
        let base = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
            .canonicalize()?;
        Self::validate_name(&manifest.name)?;
        let resolve = |items: Vec<PathBuf>| {
            items
                .into_iter()
                .map(|p| below(&base, &p))
                .collect::<PackageResult<Vec<_>>>()
        };
        let mut assets = HashMap::new();
        for (name, asset) in manifest.assets {
            Self::validate_name(&name)?;
            assets.insert(name, below(&base, &asset)?);
        }
        let mut tags = HashMap::new();
        for (name, group) in manifest.tags {
            Self::validate_name(&name)?;
            let group: Vec<AssetType> = group.into_iter().map(Category::parse).collect();
            if group.is_empty() {
                return Err(invalid("asset tags must select at least one group"));
            }
            for category in &group {
                if let AssetType::Custom(key) = category {
                    if !assets.contains_key(key) {
                        return Err(PackageError::AssetNotFound(key.clone()));
                    }
                }
            }
            tags.insert(name, group);
        }
        Ok(Self {
            name: manifest.name,
            description: manifest.description,
            author: manifest.author,
            version: manifest.version.unwrap_or_else(|| "0.1.0".into()),
            configs: resolve(manifest.configs)?,
            migrations: resolve(manifest.migrations)?,
            views: resolve(manifest.views)?,
            base_path: base,
            assets,
            tags,
        })
    }

    /// Keep the package's first-level defaults, with application values winning.
    pub fn config_values(&self, app: impl AsRef<Path>, filename: &str) -> PackageResult<Value> {
        Self::validate_name(&self.name)?;
        let relative = Path::new(filename);
        regular_child(relative)?;
        if relative.components().count() != 1 {
            return Err(invalid("expected a single config filename"));
        }
        let source = self
            .configs
            .iter()
            .find(|file| file.file_name() == relative.file_name())
            .ok_or_else(|| PackageError::AssetNotFound(filename.into()))?;
        let package = crate::publishing::checked_source(self, source)?;
        let mut value = json_or_toml(&package)?;
        let defaults = value
            .as_object_mut()
            .ok_or_else(|| invalid("config must be an object"))?;
        let local = below(app.as_ref(), &Path::new("config").join(filename))?;
        if local.try_exists()? {
            let merged = json_or_toml(&local)?;
            let custom = merged
                .as_object()
                .ok_or_else(|| invalid("application config must be an object"))?;
            defaults.extend(custom.clone());
        }
        Ok(value)
    }

    /// Application views override shared package views by namespace.
    pub fn view_file(
        &self,
        app: impl AsRef<Path>,
        name: impl AsRef<Path>,
    ) -> PackageResult<PathBuf> {
        Self::validate_name(&self.name)?;
        regular_child(name.as_ref())?;
        let local = below(
            app.as_ref(),
            &Path::new("resources/views/vendor")
                .join(&self.name)
                .join(&name),
        )?;
        if local.is_file() {
            return Ok(local);
        }
        for directory in &self.views {
            let source = crate::publishing::checked_source(self, directory)?;
            let candidate = below(&source, name.as_ref())?;
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
        Err(PackageError::AssetNotFound(
            name.as_ref().display().to_string(),
        ))
    }
    pub fn translations(&self, app: impl AsRef<Path>, locale: &str) -> PackageResult<Value> {
        Self::validate_name(&self.name)?;
        let filename = format!("{locale}.json");
        if !locale
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            || locale.is_empty()
        {
            return Err(invalid("invalid locale"));
        }
        let original = below(&self.base_path, &Path::new("lang").join(&filename))?;
        let local = below(
            app.as_ref(),
            &Path::new("lang/vendor").join(&self.name).join(&filename),
        )?;
        let mut merged = serde_json::Map::new();
        for path in [original, local] {
            if path.try_exists()? {
                let value = json_or_toml(&path)?;
                let translations = value
                    .as_object()
                    .ok_or_else(|| invalid("catalogue must be an object"))?;
                merged.extend(translations.clone());
            }
        }
        Ok(Value::Object(merged))
    }
}
