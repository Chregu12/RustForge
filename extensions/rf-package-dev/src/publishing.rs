//! Asset publishing utilities

use crate::{
    manifest::{below, invalid, linked, regular_child},
    Package, PackageError, PackageResult,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
};

/// Types of assets that can be published
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AssetType {
    /// Configuration files
    Config,
    /// Database migrations
    Migrations,
    /// View templates
    Views,
    Translations,
    /// Public assets (CSS, JS, images)
    Public,
    /// Custom asset type
    Custom(String),
}

impl AssetType {
    /// Get the default publish path for this asset type
    pub fn default_path(&self) -> &str {
        match self {
            AssetType::Config => "config",
            AssetType::Migrations => "migrations",
            AssetType::Views => "resources/views/vendor",
            AssetType::Translations => "lang/vendor",
            AssetType::Public => "public/vendor",
            AssetType::Custom(name) => name,
        }
    }
}

/// Publishing configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublishConfig {
    /// Whether to overwrite existing files
    pub overwrite: bool,

    /// Whether to create backup of existing files
    pub backup: bool,

    /// Backup suffix
    pub backup_suffix: String,

    /// Whether to be verbose
    pub verbose: bool,
}

impl Default for PublishConfig {
    fn default() -> Self {
        Self {
            overwrite: false,
            backup: true,
            backup_suffix: ".bak".to_string(),
            verbose: false,
        }
    }
}

/// Actions are calculated before any output is written.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum PublishAction {
    Create,
    Update,
    Keep,
    Identical,
}

#[derive(Clone, Debug, Serialize)]
pub struct PublishEntry {
    pub package: String,
    pub path: PathBuf,
    pub action: PublishAction,
    #[serde(skip)]
    source: PathBuf,
    #[serde(skip)]
    source_root: PathBuf,
}
impl PublishEntry {
    pub fn changes(&self) -> bool {
        matches!(self.action, PublishAction::Update | PublishAction::Create)
    }
}

pub(crate) fn checked_source(package: &Package, src: &Path) -> PackageResult<PathBuf> {
    let rel = src
        .strip_prefix(&package.base_path)
        .map_err(|_| invalid("asset is outside the package"))?;
    let base = package.base_path.canonicalize()?;
    let path = below(&base, rel)?;
    if !path.try_exists()? {
        return Err(PackageError::AssetNotFound(path.display().to_string()));
    }
    Ok(path)
}
fn validate_file(path: &Path) -> PackageResult<()> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() || linked(&meta) {
        return Err(invalid(format!("expected regular file {}", path.display())));
    }
    Ok(())
}

fn same_files(a: &Path, b: &Path) -> PackageResult<bool> {
    use std::io::Read;
    let mut a = fs::File::open(a)?;
    let mut b = fs::File::open(b)?;
    if a.metadata()?.len() != b.metadata()?.len() {
        return Ok(false);
    }
    let mut left = [0; 8192];
    let mut right = [0; 8192];
    loop {
        let n = a.read(&mut left)?;
        if n == 0 {
            return Ok(b.read(&mut right)? == 0);
        }
        b.read_exact(&mut right[..n])?;
        if left[..n] != right[..n] {
            return Ok(false);
        }
    }
}
fn stage(path: &Path, dir: &Path) -> PackageResult<tempfile::NamedTempFile> {
    let mut input = fs::File::open(path)?;
    let mut out = tempfile::NamedTempFile::new_in(dir)?;
    std::io::copy(&mut input, out.as_file_mut())?;
    out.as_file_mut().sync_all()?;
    Ok(out)
}

impl Package {
    /// Select all groups declared by this package, in deterministic order.
    pub fn groups(&self) -> Vec<AssetType> {
        let mut groups = Vec::new();
        if !self.configs.is_empty() {
            groups.push(AssetType::Config);
        }
        if !self.migrations.is_empty() {
            groups.push(AssetType::Migrations);
        }
        if !self.views.is_empty() {
            groups.push(AssetType::Views);
        }
        if self.base_path.join("lang").exists() {
            groups.push(AssetType::Translations);
        }
        if self.base_path.join("public").exists() {
            groups.push(AssetType::Public);
        }
        let mut names: Vec<_> = self.assets.keys().cloned().collect();
        names.sort();
        groups.extend(names.into_iter().map(AssetType::Custom));
        groups
    }
}

/// Build a complete multi-package file inventory, including conflicts.
/// Destinations are relative to an existing application directory.
pub struct PublishPlan {
    root: PathBuf,
    config: PublishConfig,
    existing_only: bool,
    entries: BTreeMap<String, PublishEntry>,
}

impl PublishPlan {
    pub fn new(application: impl AsRef<Path>, config: PublishConfig) -> PackageResult<Self> {
        let app = application.as_ref();
        let meta = fs::symlink_metadata(app)?;
        if linked(&meta) || !meta.is_dir() {
            return Err(invalid("application must be a directory"));
        }
        if config.backup
            && (config.backup_suffix.is_empty()
                || !config.backup_suffix.starts_with('.')
                || !config
                    .backup_suffix
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_')))
        {
            return Err(invalid("invalid backup suffix"));
        }
        Ok(Self {
            root: app.canonicalize()?,
            config,
            existing_only: false,
            entries: BTreeMap::new(),
        })
    }
    pub fn existing_only(mut self, enabled: bool) -> Self {
        self.existing_only = enabled;
        self
    }
    pub fn entries(&self) -> impl ExactSizeIterator<Item = &PublishEntry> {
        self.entries.values()
    }
    pub fn add(&mut self, p: &Package, kind: AssetType) -> PackageResult<()> {
        Package::validate_name(&p.name)?;
        let dest = match &kind {
            AssetType::Config => PathBuf::from("config"),
            AssetType::Migrations => PathBuf::from("src/migrations"),
            AssetType::Views => Path::new("resources/views/vendor").join(&p.name),
            AssetType::Translations => Path::new("lang/vendor").join(&p.name),
            AssetType::Public => Path::new("public/vendor").join(&p.name),
            AssetType::Custom(name) => {
                Package::validate_name(name)?;
                Path::new("resources/vendor").join(&p.name).join(name)
            }
        };
        self.group(p, &kind, &dest)
    }
    fn group(&mut self, p: &Package, kind: &AssetType, dest: &Path) -> PackageResult<()> {
        let sources: Vec<PathBuf> = match kind {
            AssetType::Config => p.configs.clone(),
            AssetType::Migrations => p.migrations.clone(),
            AssetType::Views => p.views.clone(),
            AssetType::Public => vec![p.base_path.join("public")],
            AssetType::Translations => vec![p.base_path.join("lang")],
            AssetType::Custom(key) => vec![p
                .assets
                .get(key)
                .ok_or_else(|| PackageError::AssetNotFound(key.clone()))?
                .clone()],
        };
        if sources.is_empty() {
            return Err(invalid(format!("{} does not declare {kind:?}", p.name)));
        }
        for item in sources {
            let src = checked_source(p, &item)?;
            let out = if src.is_file() || matches!(kind, AssetType::Migrations) {
                dest.join(src.file_name().ok_or_else(|| invalid("missing filename"))?)
            } else {
                dest.to_owned()
            };
            self.walk(p, &src, &out, 0)?;
        }
        Ok(())
    }
    fn walk(&mut self, p: &Package, src: &Path, dest: &Path, depth: u8) -> PackageResult<()> {
        if depth > 64 || self.entries.len() >= 100_000 {
            return Err(invalid("package resource limit reached"));
        }
        let meta = fs::symlink_metadata(src)?;
        if linked(&meta) {
            return Err(invalid("cannot publish a linked resource"));
        }
        if meta.is_dir() {
            let mut children = fs::read_dir(src)?.collect::<std::io::Result<Vec<_>>>()?;
            children.sort_by_key(|entry| entry.file_name());
            for entry in children {
                let name = entry.file_name();
                regular_child(Path::new(&name))?;
                self.walk(p, &entry.path(), &dest.join(name), depth + 1)?;
            }
            return Ok(());
        }
        validate_file(src)?;
        let target = below(&self.root, dest)?;
        if target == src {
            return Err(invalid("asset destination equals its source"));
        }
        let key = portable_key(dest);
        if let Some(prior) = self.entries.get(&key) {
            if prior.source == src && prior.path == dest {
                return Ok(());
            }
            return Err(invalid(format!(
                "two package assets target {}",
                dest.display()
            )));
        }
        let action = self.action(src, &target)?;
        self.entries.insert(
            key,
            PublishEntry {
                package: p.name.clone(),
                path: dest.to_path_buf(),
                source: src.to_owned(),
                source_root: p.base_path.canonicalize()?,
                action,
            },
        );
        Ok(())
    }
    fn action(&self, src: &Path, target: &Path) -> PackageResult<PublishAction> {
        if !target.try_exists()? {
            return Ok(if self.existing_only {
                PublishAction::Keep
            } else {
                PublishAction::Create
            });
        }
        validate_file(target)?;
        Ok(if same_files(src, target)? {
            PublishAction::Identical
        } else if self.config.overwrite {
            PublishAction::Update
        } else {
            PublishAction::Keep
        })
    }
    fn backup(&self, op: &PublishEntry) -> Option<PathBuf> {
        if op.action != PublishAction::Update || !self.config.backup {
            return None;
        }
        let mut name = op.path.as_os_str().to_owned();
        name.push(&self.config.backup_suffix);
        Some(PathBuf::from(name))
    }
    pub fn validate(&self) -> PackageResult<()> {
        let mut all: BTreeSet<_> = self.entries.keys().cloned().collect();
        for op in self.entries() {
            let target = below(&self.root, &op.path)?;
            let relative = op
                .source
                .strip_prefix(&op.source_root)
                .map_err(|_| invalid("source no longer in package"))?;
            let src = below(&op.source_root, relative)?;
            validate_file(&src)?;
            if self.action(&src, &target)? != op.action {
                return Err(invalid(
                    "files changed during publication, rebuild the plan",
                ));
            }
            if let Some(rel) = self.backup(op) {
                let backup = below(&self.root, &rel)?;
                if backup.try_exists()? || !all.insert(portable_key(&rel)) {
                    return Err(invalid(format!(
                        "backup already exists or conflicts with {}",
                        rel.display()
                    )));
                }
            }
        }
        for key in &all {
            let p = Path::new(key);
            if p.ancestors()
                .skip(1)
                .any(|dir| all.contains(&portable_key(dir)))
            {
                return Err(invalid(format!(
                    "destination conflicts with a file at {key}"
                )));
            }
        }
        Ok(())
    }

    /// Preflight all outputs before the first write. Each file is staged next
    /// to its destination and published with a single per-file replacement.
    pub fn apply(&self) -> PackageResult<()> {
        self.validate()?;
        for op in self.entries().filter(|entry| entry.changes()) {
            let target = below(&self.root, &op.path)?;
            let parent = target
                .parent()
                .ok_or_else(|| invalid("invalid destination"))?;
            fs::create_dir_all(parent)?;
            let temp = stage(&op.source, parent)?;
            if let Some(rel) = self.backup(op) {
                let backup = below(&self.root, &rel)?;
                stage(&target, parent)?
                    .persist_noclobber(backup)
                    .map_err(|e| e.error)?;
            }
            if op.action == PublishAction::Update {
                temp.persist(&target).map_err(|e| e.error)?;
            } else {
                temp.persist_noclobber(&target).map_err(|e| e.error)?;
            }
            if self.config.verbose {
                println!("{} {}", op.package, op.path.display());
            }
        }
        Ok(())
    }
}
fn portable_key(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/").to_lowercase()
}

pub struct Publisher {
    package: Package,
    config: PublishConfig,
}
impl Publisher {
    pub fn new(package: Package) -> Self {
        Self::with_config(package, PublishConfig::default())
    }
    pub fn with_config(package: Package, config: PublishConfig) -> Self {
        Self { package, config }
    }
    pub async fn publish(&self, kind: AssetType, dest: impl AsRef<Path>) -> PackageResult<()> {
        let dest = dest.as_ref();
        fs::create_dir_all(dest)?;
        let mut plan = PublishPlan::new(dest, self.config.clone())?;
        plan.group(&self.package, &kind, Path::new(""))?;
        plan.apply()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_asset_type_default_path() {
        assert_eq!(AssetType::Config.default_path(), "config");
        assert_eq!(AssetType::Migrations.default_path(), "migrations");
        assert_eq!(AssetType::Views.default_path(), "resources/views/vendor");
        assert_eq!(AssetType::Public.default_path(), "public/vendor");
    }

    #[test]
    fn test_publish_config_default() {
        let config = PublishConfig::default();
        assert!(!config.overwrite);
        assert!(config.backup);
        assert_eq!(config.backup_suffix, ".bak");
    }

    #[tokio::test]
    async fn test_copy_file() {
        let temp = TempDir::new().unwrap();
        let src_file = temp.path().join("source.txt");
        std::fs::write(&src_file, "test content").unwrap();

        let package = Package::new("test-package")
            .base_path(temp.path())
            .config("source.txt")
            .build()
            .unwrap();

        let publisher = Publisher::new(package);
        let dest_dir = temp.path().join("dest");

        publisher
            .publish(AssetType::Config, &dest_dir)
            .await
            .unwrap();

        let dest_file = dest_dir.join("source.txt");
        assert!(dest_file.exists());
        assert_eq!(std::fs::read_to_string(dest_file).unwrap(), "test content");
    }

    #[tokio::test]
    async fn test_overwrite_protection() {
        let temp = TempDir::new().unwrap();
        let src_file = temp.path().join("source.txt");
        std::fs::write(&src_file, "new content").unwrap();

        let dest_dir = temp.path().join("dest");
        std::fs::create_dir_all(&dest_dir).unwrap();
        let dest_file = dest_dir.join("source.txt");
        std::fs::write(&dest_file, "old content").unwrap();

        let package = Package::new("test-package")
            .base_path(temp.path())
            .config("source.txt")
            .build()
            .unwrap();

        let publisher = Publisher::new(package);
        publisher
            .publish(AssetType::Config, &dest_dir)
            .await
            .unwrap();

        // Should not overwrite
        assert_eq!(std::fs::read_to_string(&dest_file).unwrap(), "old content");
    }
}
