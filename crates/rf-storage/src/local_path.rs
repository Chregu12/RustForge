use crate::{StorageError, StorageResult};
use std::fs::{self, Metadata};
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

pub(crate) fn relative_key(key: &str) -> StorageResult<&Path> {
    // The leading slash used for a logical storage root is optional.
    let key = key.strip_prefix('/').unwrap_or(key);
    let path = Path::new(key);
    if key.starts_with(['/', '\\'])
        || key.contains('\0')
        || key.split(['/', '\\']).any(|part| part == "..")
        || path
            .components()
            .any(|part| !matches!(part, Component::Normal(_) | Component::CurDir))
    {
        return Err(StorageError::InvalidPath(
            "Expected a relative storage key".into(),
        ));
    }

    #[cfg(windows)]
    for part in path.components() {
        if let Component::Normal(part) = part {
            validate_windows_name(part.to_str().expect("key came from a UTF-8 string"))?;
        }
    }

    Ok(path)
}

pub(crate) fn validate_windows_name(name: &str) -> StorageResult<()> {
    // Win32 normalizes trailing dots/spaces and recognizes devices even with an extension.
    let stem = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    let numbered_device = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|number| {
            matches!(
                number,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        });
    if numbered_device
        || matches!(
            stem.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        )
        || name.ends_with(['.', ' '])
        || name
            .chars()
            .any(|ch| ch <= '\u{1F}' || "<>:\"|?*".contains(ch))
    {
        return Err(StorageError::InvalidPath(
            "Invalid Windows storage name".into(),
        ));
    }
    Ok(())
}

/// Resolve a storage key inside the configured root. For a new path, validate
/// the nearest existing ancestor before the caller creates directories.
/// The application must control filesystem changes inside the storage root.
pub(crate) fn resolve(root: &Path, key: &str) -> StorageResult<PathBuf> {
    let relative = relative_key(key)?;
    let root = if root.as_os_str().is_empty() {
        Path::new(".")
    } else {
        root
    };
    let full = root.join(relative);
    let canonical_root = match root.canonicalize() {
        Ok(root) => root,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            // The facade creates its root lazily. An existing dangling link
            // cannot be treated as a new directory.
            return match fs::symlink_metadata(root) {
                Err(missing) if missing.kind() == ErrorKind::NotFound => Ok(full),
                Ok(_) => Err(error.into()),
                Err(other) => Err(other.into()),
            };
        }
        Err(error) => return Err(error.into()),
    };

    for ancestor in full.ancestors() {
        match ancestor.canonicalize() {
            Ok(candidate) if candidate.starts_with(&canonical_root) => return Ok(full),
            Ok(_) => break,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                match fs::symlink_metadata(ancestor) {
                    Err(missing) if missing.kind() == ErrorKind::NotFound => continue,
                    Ok(_) => return Err(error.into()),
                    Err(other) => return Err(other.into()),
                }
            }
            Err(error) => return Err(error.into()),
        }
    }

    Err(StorageError::InvalidPath(
        "Path outside storage root".into(),
    ))
}

pub(crate) fn is_link(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    metadata.file_type().is_symlink()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_relative_storage_keys() {
        assert_eq!(
            relative_key("/docs/página..txt").unwrap(),
            Path::new("docs/página..txt")
        );
        assert_eq!(relative_key("").unwrap(), Path::new(""));
        for key in ["//remote/share", "docs/../report.txt", "invalid\0name"] {
            assert!(relative_key(key).is_err(), "{key:?}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn accepts_ordinary_windows_storage_names() {
        assert_eq!(
            relative_key(r"/docs\weekly report.txt").unwrap(),
            Path::new(r"docs\weekly report.txt")
        );
        for key in [
            r"C:\reports\weekly.txt",
            r"\reported\weekly.txt",
            r"\\fileserver\reports\weekly.txt",
            "docs/report:metadata",
            "docs/aux.txt",
            "docs/COM¹.txt",
            "docs/welcome. ",
        ] {
            assert!(relative_key(key).is_err(), "{key:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn validates_existing_ancestors_of_new_storage_paths() {
        use std::os::unix::fs::symlink;
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("disk");
        let sibling = fixture.path().join("other");
        fs::create_dir_all(root.join("docs")).unwrap();
        fs::create_dir(&sibling).unwrap();
        symlink(root.join("docs"), root.join("in-disk")).unwrap();
        symlink(sibling, root.join("out-of-disk")).unwrap();
        symlink(root.join("missing"), root.join("dangling")).unwrap();

        assert!(resolve(&root, "in-disk/new/draft.txt").is_ok());
        assert!(matches!(
            resolve(&root, "out-of-disk/new/draft.txt"),
            Err(StorageError::InvalidPath(_))
        ));
        assert!(resolve(&root, "dangling").is_err());
    }
}
