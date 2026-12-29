use std::{
    collections::BTreeSet,
    ffi::OsStr,
    fs,
    path::{Component, Path, PathBuf},
    process::Command,
};

use anyhow::{bail, Context, Result};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

#[derive(Clone, Copy)]
pub(super) enum Selection<'a> {
    All,
    Dirty,
    Diff(&'a str),
}

pub(super) struct Excludes {
    paths: GlobSet,
    names: GlobSet,
    exact: BTreeSet<PathBuf>,
}

impl Excludes {
    pub(super) fn new<'a>(
        paths: impl IntoIterator<Item = &'a String>,
        names: &[String],
        exact: &[PathBuf],
    ) -> Result<Self> {
        let mut path_patterns = GlobSetBuilder::new();
        for pattern in paths {
            let pattern = pattern.replace('\\', "/");
            add_glob(&mut path_patterns, &pattern)?;
            if !pattern.contains('/') {
                add_glob(&mut path_patterns, &format!("**/{pattern}"))?;
            }
        }
        let mut name_patterns = GlobSetBuilder::new();
        for pattern in names {
            add_glob(&mut name_patterns, pattern)?;
        }
        let exact = exact
            .iter()
            .map(|path| local_path(path))
            .collect::<Result<_>>()?;
        Ok(Self {
            paths: path_patterns.build()?,
            names: name_patterns.build()?,
            exact,
        })
    }

    fn skips_path(&self, path: &Path) -> bool {
        path.components().any(|component| {
            matches!(
                component.as_os_str().to_str(),
                Some(".git" | "target" | "vendor" | "node_modules")
            )
        }) || path.ancestors().any(|part| self.paths.is_match(part))
            || self.exact.contains(path)
    }

    fn skips_file(&self, path: &Path) -> bool {
        self.skips_path(path)
            || path
                .file_name()
                .is_some_and(|name| self.names.is_match(Path::new(name)))
    }
}

fn add_glob(builder: &mut GlobSetBuilder, pattern: &str) -> Result<()> {
    if pattern.is_empty() {
        bail!("exclude patterns cannot be empty");
    }
    builder.add(
        GlobBuilder::new(pattern)
            .literal_separator(true)
            .backslash_escape(false)
            .build()
            .with_context(|| format!("invalid exclude pattern {pattern:?}"))?,
    );
    Ok(())
}

fn local_path(path: &Path) -> Result<PathBuf> {
    if path
        .components()
        .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir))
    {
        bail!(
            "path must stay under the project directory: {}",
            path.display()
        );
    }
    Ok(path
        .components()
        .filter_map(|part| match part {
            Component::Normal(name) => Some(name),
            _ => None,
        })
        .collect())
}

fn relative_path(root: &Path, invoked_from: &Path, scope: &Path) -> Result<PathBuf> {
    if scope.is_absolute() {
        return local_path(
            scope
                .strip_prefix(root)
                .or_else(|_| scope.strip_prefix(invoked_from))
                .with_context(|| format!("{} is outside the project directory", scope.display()))?,
        );
    }
    local_path(scope)
}

pub(super) fn checked_path(root: &Path, path: &Path) -> Result<PathBuf> {
    existing_path(root, path)?.with_context(|| {
        format!(
            "path is missing or is a symbolic link or junction: {}",
            path.display()
        )
    })
}

fn existing_path(root: &Path, path: &Path) -> Result<Option<PathBuf>> {
    let mut location = root.to_path_buf();
    for part in local_path(path)?.components() {
        location.push(part);
        let metadata = match fs::symlink_metadata(&location) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| format!("inspect {}", location.display()))
            }
        };
        if is_link(&metadata) {
            return Ok(None);
        }
    }
    Ok(Some(location))
}

fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    metadata.file_type().is_symlink()
}

pub(super) fn select(
    root: &Path,
    invoked_from: &Path,
    paths: &[PathBuf],
    excludes: &Excludes,
    selection: Selection<'_>,
) -> Result<BTreeSet<PathBuf>> {
    let scopes: Vec<_> = if paths.is_empty() {
        vec![PathBuf::new()]
    } else {
        paths
            .iter()
            .map(|path| {
                let relative = relative_path(root, invoked_from, path)?;
                checked_path(root, &relative)?;
                Ok(relative)
            })
            .collect::<Result<_>>()?
    };

    let mut chosen = BTreeSet::new();
    match selection {
        Selection::All => {
            for directory in scopes {
                visit(root, directory, excludes, &mut chosen)?;
            }
        }
        selection => {
            for path in git_paths(root, selection)? {
                if handles_rust(&path)
                    && scopes.iter().any(|scope| path.starts_with(scope))
                    && !excludes.skips_file(&path)
                    && existing_path(root, &path)?.is_some_and(|file| file.is_file())
                {
                    chosen.insert(path);
                }
            }
        }
    }
    Ok(chosen)
}

fn visit(
    root: &Path,
    relative: PathBuf,
    excludes: &Excludes,
    chosen: &mut BTreeSet<PathBuf>,
) -> Result<()> {
    if excludes.skips_path(&relative) {
        return Ok(());
    }
    let path = root.join(&relative);
    let metadata =
        fs::symlink_metadata(&path).with_context(|| format!("inspect {}", path.display()))?;
    if is_link(&metadata) {
        return Ok(());
    }
    if metadata.is_dir() {
        for entry in fs::read_dir(&path).with_context(|| format!("list {}", path.display()))? {
            visit(root, relative.join(entry?.file_name()), excludes, chosen)?;
        }
    } else if metadata.is_file() && handles_rust(&relative) && !excludes.skips_file(&relative) {
        chosen.insert(relative);
    }
    Ok(())
}

fn handles_rust(path: &Path) -> bool {
    path.extension() == Some(OsStr::new("rs"))
}

fn git(root: &Path, arguments: &[&str]) -> Result<Vec<u8>> {
    let result = Command::new("git")
        .current_dir(root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["--no-pager", "-c", "core.fsmonitor=false"])
        .args(arguments)
        .output()
        .context("run Git for the format filter")?;
    if !result.status.success() {
        bail!(
            "git {} failed: {}",
            arguments.join(" "),
            String::from_utf8_lossy(&result.stderr).trim()
        );
    }
    Ok(result.stdout)
}

fn git_paths(root: &Path, selection: Selection<'_>) -> Result<BTreeSet<PathBuf>> {
    let top = git(root, &["rev-parse", "--show-toplevel"])?;
    let repository = PathBuf::from(native_path(trim_record(&top))?).canonicalize()?;
    let bytes = match selection {
        Selection::Dirty => git(
            &repository,
            &[
                "status",
                "--porcelain=v1",
                "-z",
                "--untracked-files=all",
                "--no-renames",
                "--ignore-submodules=all",
            ],
        )?,
        Selection::Diff(revision) => {
            let reference = format!("{revision}^{{commit}}");
            let oid = git(
                &repository,
                &["rev-parse", "--verify", "--end-of-options", &reference],
            )?;
            let oid = std::str::from_utf8(trim_record(&oid))?;
            let base = git(&repository, &["merge-base", oid, "HEAD"])?;
            let base = std::str::from_utf8(trim_record(&base))?;
            git(
                &repository,
                &[
                    "diff",
                    "--name-only",
                    "-z",
                    "--no-renames",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--ignore-submodules=all",
                    "--diff-filter=ACMRTUXB",
                    base,
                    "--",
                ],
            )?
        }
        Selection::All => unreachable!("Git selection requires an explicit filter"),
    };

    let mut chosen = BTreeSet::new();
    for record in bytes
        .split(|byte| *byte == 0)
        .filter(|field| !field.is_empty())
    {
        let path = if matches!(selection, Selection::Dirty) {
            if record.get(2) != Some(&b' ') {
                bail!("Git returned an invalid status record");
            }
            &record[3..]
        } else {
            record
        };
        let relative = local_path(Path::new(native_path(path)?))?;
        if let Ok(selected) = repository.join(relative).strip_prefix(root) {
            chosen.insert(selected.to_owned());
        }
    }
    Ok(chosen)
}

fn trim_record(record: &[u8]) -> &[u8] {
    let line = record.strip_suffix(b"\n").unwrap_or(record);
    if cfg!(windows) {
        line.strip_suffix(b"\r").unwrap_or(line)
    } else {
        line
    }
}

#[cfg(unix)]
fn native_path(bytes: &[u8]) -> Result<&OsStr> {
    use std::os::unix::ffi::OsStrExt;
    Ok(OsStr::from_bytes(bytes))
}

#[cfg(not(unix))]
fn native_path(bytes: &[u8]) -> Result<&OsStr> {
    Ok(OsStr::new(
        std::str::from_utf8(bytes).context("decode a Git path")?,
    ))
}
