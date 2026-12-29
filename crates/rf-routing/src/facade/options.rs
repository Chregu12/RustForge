use super::dispatch::RouteBuildError;
use regex::Regex;
use std::collections::{BTreeMap, HashMap};

pub(super) const CONSTRAINT: &str = "where:";
pub(super) const EXCLUDE: &str = "without_middleware:";

pub(super) fn route_patterns(uri: &str) -> Result<Vec<String>, RouteBuildError> {
    let Some(path) = uri.strip_prefix('/') else {
        return Err(RouteBuildError(format!("invalid route {uri:?}")));
    };
    let mut routes = Vec::new();
    let mut pattern = String::new();
    let mut optional = false;
    for segment in path.split('/') {
        if let Some(name) = segment
            .strip_prefix('{')
            .and_then(|part| part.strip_suffix("?}"))
        {
            if name.is_empty()
                || !name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            {
                return Err(RouteBuildError(format!(
                    "invalid optional parameter in {uri:?}"
                )));
            }
            optional = true;
            routes.push(if pattern.is_empty() {
                "/".into()
            } else {
                pattern.clone()
            });
            pattern.push('/');
            pattern.push('{');
            pattern.push_str(name);
            pattern.push('}');
            continue;
        }
        if optional {
            return Err(RouteBuildError(format!(
                "optional parameters must be trailing in {uri:?}"
            )));
        }
        pattern.push('/');
        pattern.push_str(segment);
    }
    routes.push(pattern);
    Ok(routes)
}

pub(super) fn compile_pattern(source: &str) -> Result<Regex, regex::Error> {
    Regex::new(&format!(r"\A(?:{source})\z"))
}

pub(super) fn constraints<'a>(
    uri: &str,
    metadata: impl IntoIterator<Item = (&'a String, &'a String)>,
    defaults: &HashMap<String, Regex>,
) -> Result<Vec<(String, Regex)>, RouteBuildError> {
    let mut parameters: BTreeMap<_, _> = uri
        .split('/')
        .filter_map(|segment| {
            let name = segment.strip_prefix('{')?.strip_suffix('}')?;
            let name = name.strip_prefix('*').unwrap_or(name);
            let name = name.strip_suffix('?').unwrap_or(name);
            Some((name, defaults.get(name).cloned()))
        })
        .collect();
    for (key, source) in metadata {
        let Some(name) = key.strip_prefix(CONSTRAINT) else {
            continue;
        };
        let pattern = parameters.get_mut(name).ok_or_else(|| {
            RouteBuildError(format!(
                "{uri}: missing parameter {name:?} for route constraint"
            ))
        })?;
        *pattern = Some(compile_pattern(source).map_err(|error| {
            RouteBuildError(format!("{uri}: invalid constraint for {name:?}: {error}"))
        })?);
    }
    Ok(parameters
        .into_iter()
        .filter_map(|(name, pattern)| pattern.map(|pattern| (name.to_owned(), pattern)))
        .collect())
}
