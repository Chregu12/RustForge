//! Project-scoped Rust formatting for `forge pint` and `forge fmt`.

mod files;
mod formatter;

use std::{
    env, fmt, fs,
    io::Write,
    path::{Path, PathBuf},
};

use anyhow::{bail, Context, Result};
use clap::{Args, ValueEnum};
use serde::Deserialize;

use files::{Excludes, Selection};
use formatter::Formatter;

#[derive(Debug, Args)]
pub struct FormatOptions {
    /// Rust source files or directories relative to the current project directory.
    #[arg(value_name = "PATH")]
    paths: Vec<PathBuf>,

    /// Check formatting without writing. Exit with code 1 if files need changes.
    #[arg(long = "test", visible_aliases = ["dry-run", "check", "ci"], conflicts_with = "repair")]
    check: bool,

    /// Format files and exit with code 1 if any file was changed.
    #[arg(long)]
    repair: bool,

    /// Restrict formatting to staged, unstaged and untracked Git files.
    #[arg(long, conflicts_with = "diff")]
    dirty: bool,

    /// Restrict formatting to tracked changes since the merge base with a Git revision.
    #[arg(long, value_name = "REF")]
    diff: Option<String>,

    /// Exclude a project-relative path or glob. Repeat to exclude multiple paths.
    #[arg(long, value_name = "GLOB")]
    exclude: Vec<String>,

    /// Select formatting defaults.
    #[arg(long, value_enum)]
    preset: Option<Preset>,

    /// Read formatting settings from this JSON file.
    #[arg(long, value_name = "FILE")]
    config: Option<PathBuf>,

    /// Override rustfmt.toml discovery with a specific Rustfmt configuration file.
    #[arg(long, value_name = "FILE")]
    rustfmt_config: Option<PathBuf>,

    /// Override the Rust syntax edition detected from Cargo.toml.
    #[arg(long, value_enum)]
    edition: Option<Edition>,

    /// Print every selected file and whether its formatting changes.
    #[arg(short, long)]
    verbose: bool,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
enum Preset {
    #[default]
    Standard,
    Compact,
    Wide,
}

impl Preset {
    fn max_width(self) -> Option<i64> {
        match self {
            Self::Standard => None,
            Self::Compact => Some(80),
            Self::Wide => Some(120),
        }
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Edition {
    #[value(name = "2015")]
    Rust2015,
    #[value(name = "2018")]
    Rust2018,
    #[value(name = "2021")]
    Rust2021,
    #[value(name = "2024")]
    Rust2024,
}

impl Edition {
    fn as_str(self) -> &'static str {
        match self {
            Self::Rust2015 => "2015",
            Self::Rust2018 => "2018",
            Self::Rust2021 => "2021",
            Self::Rust2024 => "2024",
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Config {
    preset: Preset,
    exclude: Vec<String>,
    #[serde(rename = "notName", alias = "not_name")]
    not_name: Vec<String>,
    #[serde(rename = "notPath", alias = "not_path")]
    not_path: Vec<PathBuf>,
    #[serde(rename = "rustfmtConfig", alias = "rustfmt_config")]
    rustfmt_config: Option<PathBuf>,
    rules: toml::Table,
}

impl Config {
    fn load(root: &Path, explicit: Option<&Path>) -> Result<Self> {
        let path = explicit.map_or_else(|| root.join("forge-pint.json"), |path| root.join(path));
        let source = match fs::read(&path) {
            Ok(source) => source,
            Err(error) if explicit.is_none() && error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
        };
        let mut config: Self =
            serde_json::from_slice(&source).with_context(|| format!("parse {}", path.display()))?;
        if let Some(rustfmt) = &mut config.rustfmt_config {
            *rustfmt = path
                .parent()
                .context("format configuration has no directory")?
                .join(&*rustfmt);
        }
        Ok(config)
    }
}

/// A successful review or repair found a formatting difference.
#[derive(Debug)]
pub struct FormatChanges {
    count: usize,
}

impl fmt::Display for FormatChanges {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(output, "Formatting changes in {} Rust file(s)", self.count)
    }
}

impl std::error::Error for FormatChanges {}

struct Change {
    relative: PathBuf,
    before: Vec<u8>,
    after: Vec<u8>,
}

pub fn run(options: FormatOptions) -> Result<()> {
    let invoked_from = env::current_dir()?;
    let root = invoked_from.canonicalize()?;
    let config = Config::load(&root, options.config.as_deref())?;
    let excludes = Excludes::new(
        config.exclude.iter().chain(&options.exclude),
        &config.not_name,
        &config.not_path,
    )?;
    let selection = match (options.dirty, options.diff.as_deref()) {
        (true, _) => Selection::Dirty,
        (_, Some(revision)) => Selection::Diff(revision),
        _ => Selection::All,
    };
    let paths = files::select(&root, &invoked_from, &options.paths, &excludes, selection)?;
    let mut formatter = Formatter::new(
        options.preset.unwrap_or(config.preset),
        options.edition,
        options
            .rustfmt_config
            .as_ref()
            .map(|path| root.join(path))
            .or(config.rustfmt_config),
        config.rules,
    )?;

    let mut changes = Vec::new();
    for relative in &paths {
        let path = regular_source(&root, relative)?;
        let before = fs::read(&path).with_context(|| format!("read {}", relative.display()))?;
        let after = formatter.format(&path, &before)?;
        if before != after {
            changes.push(Change {
                relative: relative.clone(),
                before,
                after,
            });
        } else if options.verbose {
            println!("Clean {}", relative.display());
        }
    }
    if !options.check {
        // Format every selected file successfully before writing any changes.
        let staged = changes
            .iter()
            .map(|change| stage_change(&root, change))
            .collect::<Result<Vec<_>>>()?;
        for change in &changes {
            validate_change(&root, change)?;
        }
        for (change, staged) in changes.iter().zip(staged) {
            let path = validate_change(&root, change)?;
            staged
                .persist(&path)
                .with_context(|| format!("replace {}", change.relative.display()))?;
        }
    }
    for change in &changes {
        let label = if options.check {
            "Would format"
        } else {
            "Formatted"
        };
        println!("{label} {}", change.relative.display());
    }
    println!("{} Rust file(s) checked", paths.len());
    if !changes.is_empty() && (options.check || options.repair) {
        return Err(FormatChanges {
            count: changes.len(),
        }
        .into());
    }
    Ok(())
}

fn validate_change(root: &Path, change: &Change) -> Result<PathBuf> {
    let path = regular_source(root, &change.relative)?;
    if fs::read(&path)? != change.before {
        bail!("{} changed during formatting", change.relative.display());
    }
    Ok(path)
}

fn regular_source(root: &Path, relative: &Path) -> Result<PathBuf> {
    let path = files::checked_path(root, relative)?;
    if !fs::metadata(&path)?.is_file() {
        bail!("{} is no longer a regular file", relative.display());
    }
    Ok(path)
}

fn stage_change(root: &Path, change: &Change) -> Result<tempfile::NamedTempFile> {
    let path = validate_change(root, change)?;
    let permissions = fs::metadata(&path)?.permissions();
    if permissions.readonly() {
        bail!("{} is read-only", change.relative.display());
    }
    let mut staged =
        tempfile::NamedTempFile::new_in(path.parent().context("file has no directory")?)?;
    staged.write_all(&change.after)?;
    staged.as_file().set_permissions(permissions)?;
    staged.as_file().sync_all()?;
    Ok(staged)
}
