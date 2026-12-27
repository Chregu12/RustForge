use std::{
    collections::HashMap,
    env,
    ffi::OsString,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
};

use anyhow::{bail, Context, Result};
use tempfile::NamedTempFile;

use super::{Edition, Preset};

pub(super) struct Formatter {
    executable: OsString,
    edition: Option<Edition>,
    override_config: Option<PathBuf>,
    rules: toml::Table,
    editions: HashMap<PathBuf, String>,
    configs: HashMap<Option<PathBuf>, NamedTempFile>,
}

impl Formatter {
    pub(super) fn new(
        preset: Preset,
        edition: Option<Edition>,
        override_config: Option<PathBuf>,
        overrides: toml::Table,
    ) -> Result<Self> {
        if let Some(path) = &override_config {
            if !path.is_file() {
                bail!("Rustfmt configuration does not exist: {}", path.display());
            }
        }
        let mut rules = toml::Table::new();
        if let Some(width) = preset.max_width() {
            rules.insert("max_width".to_owned(), toml::Value::Integer(width));
        }
        rules.extend(overrides);
        let mut executable = env::var_os("RUSTFMT").unwrap_or_else(|| "rustfmt".into());
        if Path::new(&executable).is_relative() && Path::new(&executable).components().count() > 1 {
            executable = env::current_dir()?.join(executable).into_os_string();
        }
        Ok(Self {
            executable,
            edition,
            override_config,
            rules,
            editions: HashMap::new(),
            configs: HashMap::new(),
        })
    }

    pub(super) fn format(&mut self, path: &Path, input: &[u8]) -> Result<Vec<u8>> {
        let directory = path
            .parent()
            .context("Rust source has no containing directory")?;
        let edition = self.edition_for(directory)?;
        let mut command = Command::new(&self.executable);
        command
            .current_dir(directory)
            .args(["--emit", "stdout", "--edition", &edition]);
        if let Some(config) = self.config_for(directory)? {
            command.arg("--config-path").arg(config);
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("run rustfmt (install the rustfmt component for your Rust toolchain)")?;
        let mut stdin = child.stdin.take().context("open rustfmt stdin")?;
        let (result, written) = thread::scope(|scope| {
            let writer = scope.spawn(move || stdin.write_all(input));
            (child.wait_with_output(), writer.join())
        });
        let result = result.with_context(|| format!("wait for rustfmt on {}", path.display()))?;
        let diagnostic = String::from_utf8_lossy(&result.stderr);
        if !result.status.success() {
            bail!(
                "rustfmt failed for {}: {}",
                path.display(),
                diagnostic.trim()
            );
        }
        if diagnostic.contains("Unknown configuration option")
            || diagnostic.contains("Warning: can't set")
            || diagnostic.contains("invalid key")
        {
            bail!(
                "rustfmt rejected configuration for {}: {}",
                path.display(),
                diagnostic.trim()
            );
        }
        written.map_err(|_| anyhow::anyhow!("rustfmt input writer panicked"))??;
        if !diagnostic.trim().is_empty() {
            eprintln!("rustfmt {}: {}", path.display(), diagnostic.trim());
        }
        Ok(result.stdout)
    }

    fn config_for(&mut self, directory: &Path) -> Result<Option<&Path>> {
        if self.rules.is_empty() {
            return Ok(self.override_config.as_deref());
        }
        let source = self
            .override_config
            .clone()
            .or_else(|| find_file(directory, &[".rustfmt.toml", "rustfmt.toml"]));
        if !self.configs.contains_key(&source) {
            let mut config = source
                .as_deref()
                .map(read_toml)
                .transpose()?
                .unwrap_or_default();
            config.extend(self.rules.clone());
            let mut staged = tempfile::Builder::new().suffix(".toml").tempfile()?;
            staged.write_all(toml::to_string(&config)?.as_bytes())?;
            staged.flush()?;
            self.configs.insert(source.clone(), staged);
        }
        Ok(self.configs.get(&source).map(NamedTempFile::path))
    }

    fn edition_for(&mut self, directory: &Path) -> Result<String> {
        if let Some(edition) = self.edition {
            return Ok(edition.as_str().to_owned());
        }
        let Some(path) = find_file(directory, &["Cargo.toml"]) else {
            return Ok("2021".into());
        };
        if let Some(edition) = self.editions.get(&path) {
            return Ok(edition.clone());
        }
        let edition = resolve_edition(&path)?;
        self.editions.insert(path, edition.clone());
        Ok(edition)
    }
}

fn find_file(directory: &Path, names: &[&str]) -> Option<PathBuf> {
    directory
        .ancestors()
        .flat_map(|parent| names.iter().map(move |name| parent.join(name)))
        .find(|path| path.is_file())
}

fn read_toml(path: &Path) -> Result<toml::Table> {
    let content = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    toml::from_str(&content).with_context(|| format!("parse {}", path.display()))
}

fn resolve_edition(path: &Path) -> Result<String> {
    let config = read_toml(path)?;
    let Some(package) = config.get("package").and_then(toml::Value::as_table) else {
        return Ok(workspace_edition(&config).unwrap_or("2021").to_owned());
    };
    let Some(edition) = package.get("edition") else {
        return Ok("2015".into());
    };
    if let Some(edition) = edition.as_str() {
        return Ok(edition.to_owned());
    }
    if edition.get("workspace").and_then(toml::Value::as_bool) != Some(true) {
        bail!("invalid Rust edition in {}", path.display());
    }
    let directory = path.parent().context("Cargo manifest has no directory")?;
    if let Some(workspace) = package.get("workspace").and_then(toml::Value::as_str) {
        let manifest = directory.join(workspace).join("Cargo.toml");
        let config = read_toml(&manifest)?;
        return workspace_edition(&config)
            .map(str::to_owned)
            .with_context(|| format!("no workspace package edition in {}", manifest.display()));
    }
    for ancestor in directory.ancestors() {
        let manifest = ancestor.join("Cargo.toml");
        if manifest.is_file() {
            let config = read_toml(&manifest)?;
            if config.contains_key("workspace") {
                return workspace_edition(&config)
                    .map(str::to_owned)
                    .with_context(|| {
                        format!("no workspace package edition in {}", manifest.display())
                    });
            }
        }
    }
    bail!(
        "could not find an inherited workspace edition for {}",
        path.display()
    )
}

fn workspace_edition(config: &toml::Table) -> Option<&str> {
    config
        .get("workspace")?
        .get("package")?
        .get("edition")?
        .as_str()
}
