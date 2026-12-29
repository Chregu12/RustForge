//! Applications can load language resources during startup.

use crate::{locale::normalize, I18n, I18nError, I18nResult, TranslationCatalog};
use serde_json::{Map, Value};
use std::{
    fs::{self, DirEntry},
    path::{Path, PathBuf},
    sync::Arc,
};

/// The language directory for a package. Its groups become
/// `package::group.key` translations.
pub struct LanguagePackage<'a> {
    pub namespace: &'a str,
    pub directory: &'a Path,
}

impl I18n {
    /// Load grouped JSON resources, literal-key catalogs and package overrides.
    ///
    /// Reads `app/{locale}.json` for literal keys and
    /// `app/{locale}/{group}.json` for grouped keys. Each package's directory
    /// has the same grouped layout. Application overrides in
    /// `app/vendor/{namespace}/{locale}/{group}.json` merge recursively with
    /// package defaults. Catalogs manually installed before this call remain
    /// available and are merged with the files.
    ///
    /// Call at app startup. Language directories are trusted configuration.
    pub fn load_language_files(
        mut self,
        app: impl AsRef<Path>,
        packages: &[LanguagePackage<'_>],
    ) -> I18nResult<Self> {
        let app = app.as_ref();
        for package in packages {
            if !identifier(package.namespace) {
                return Err(I18nError::ParseError(
                    "Invalid language package namespace".into(),
                ));
            }
            self.load_groups(package.directory, Some(package.namespace))?;
            self.load_literal_catalogs(package.directory)?;
            let overrides = app.join("vendor").join(package.namespace);
            if overrides
                .try_exists()
                .map_err(|error| file_error(&overrides, error))?
            {
                self.load_groups(&overrides, Some(package.namespace))?;
            }
        }

        self.load_groups(app, None)?;
        self.load_literal_catalogs(app)?;
        Ok(self)
    }

    fn load_literal_catalogs(&mut self, directory: &Path) -> I18nResult<()> {
        for entry in entries(directory)? {
            let path = entry.path();
            if let Some(locale) = json_name(&path) {
                if !locale_name(locale) || !is_file(&entry)? {
                    continue;
                }
                self.catalog_mut(locale)
                    .literal_translations
                    .extend(read_json(&path)?);
            }
        }
        Ok(())
    }

    fn load_groups(&mut self, directory: &Path, namespace: Option<&str>) -> I18nResult<()> {
        for entry in entries(directory)? {
            let path = entry.path();
            let Some(locale) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if !locale_name(locale)
                || locale == "vendor"
                || !entry
                    .file_type()
                    .map_err(|error| file_error(&path, error))?
                    .is_dir()
            {
                continue;
            }

            for file in entries(&path)? {
                let group_file = file.path();
                let Some(group) = json_name(&group_file) else {
                    continue;
                };
                if !identifier(group) || !is_file(&file)? {
                    continue;
                }
                let key = match namespace {
                    Some(namespace) => format!("{namespace}::{group}"),
                    None => group.to_owned(),
                };
                let catalog = self.catalog_mut(locale);
                merge_entry(
                    &mut catalog.translations,
                    key,
                    Value::Object(read_json(&group_file)?),
                );
            }
        }
        Ok(())
    }

    fn catalog_mut(&mut self, locale: &str) -> &mut TranslationCatalog {
        Arc::make_mut(&mut self.catalogs)
            .entry(normalize(locale))
            .or_insert_with(|| TranslationCatalog::new(locale))
    }
}

fn entries(path: &Path) -> I18nResult<Vec<DirEntry>> {
    let mut entries = fs::read_dir(path)
        .and_then(|entries| entries.collect::<Result<Vec<_>, _>>())
        .map_err(|error| file_error(path, error))?;
    entries.sort_unstable_by_key(|entry| entry.file_name());
    Ok(entries)
}

fn is_file(entry: &DirEntry) -> I18nResult<bool> {
    entry
        .file_type()
        .map(|kind| kind.is_file())
        .map_err(|error| file_error(entry.path(), error))
}

fn json_name(path: &Path) -> Option<&str> {
    (path.extension()? == "json").then_some(path.file_stem()?.to_str()?)
}

fn locale_name(name: &str) -> bool {
    identifier(&normalize(name))
}

fn identifier(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

fn read_json(path: &Path) -> I18nResult<Map<String, Value>> {
    let bytes = fs::read(path).map_err(|error| file_error(path, error))?;
    serde_json::from_slice(&bytes).map_err(|error| file_error(path, error))
}

fn file_error(path: impl Into<PathBuf>, error: impl std::fmt::Display) -> I18nError {
    I18nError::ParseError(format!("{}: {error}", path.into().display()))
}

fn merge_entry(
    translations: &mut std::collections::HashMap<String, Value>,
    key: String,
    value: Value,
) {
    match translations.entry(key) {
        std::collections::hash_map::Entry::Occupied(mut entry) => merge(entry.get_mut(), value),
        std::collections::hash_map::Entry::Vacant(entry) => {
            entry.insert(value);
        }
    }
}

fn merge(previous: &mut Value, next: Value) {
    if let (Some(previous), Value::Object(next)) = (previous.as_object_mut(), &next) {
        for (key, value) in next {
            if let Some(old) = previous.get_mut(key) {
                merge(old, value.clone());
            } else {
                previous.insert(key.clone(), value.clone());
            }
        }
    } else {
        *previous = next;
    }
}
