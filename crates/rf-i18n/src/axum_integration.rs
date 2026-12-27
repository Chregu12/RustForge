use crate::{
    locale::{normalize, parents, primary},
    I18n,
};
use axum::{
    extract::{FromRequestParts, Query},
    http::{header, request::Parts, HeaderMap, HeaderValue},
};
use serde::Deserialize;
use std::{cmp::Reverse, collections::HashSet, convert::Infallible, sync::Arc};

#[derive(Deserialize)]
struct LocaleQuery {
    locale: Option<String>,
}

struct Preference {
    tag: String,
    quality: u16,
    position: usize,
}

/// The locale selected for this request.
///
/// Install `Extension(Arc<I18n>)` to negotiate against configured catalogs.
/// A supported `?locale=` override takes precedence, then the weighted headers
/// are considered, then the configured default is used. Without an extension,
/// the extractor retains its primary-language behavior and defaults to `en`.
#[derive(Debug, Clone)]
pub struct AcceptLanguage(pub String);

impl AcceptLanguage {
    /// Headers for responses whose content was negotiated by this extractor.
    pub fn response_headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::VARY, HeaderValue::from_static("Accept-Language"));
        let tag = normalize(&self.0);
        if valid_tag(&tag) {
            if let Ok(tag) = HeaderValue::from_str(&tag) {
                headers.insert(header::CONTENT_LANGUAGE, tag);
            }
        }
        headers
    }
}

impl<S: Send + Sync> FromRequestParts<S> for AcceptLanguage {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let override_tag = Query::<LocaleQuery>::try_from_uri(&parts.uri)
            .ok()
            .and_then(|query| query.0.locale)
            .map(|tag| normalize(&tag))
            .filter(|tag| valid_tag(tag));
        let preferences = parse(
            parts
                .headers
                .get_all(header::ACCEPT_LANGUAGE)
                .iter()
                .filter_map(|value| value.to_str().ok()),
        );
        let i18n = parts
            .extensions
            .get::<Arc<I18n>>()
            .map(Arc::as_ref)
            .or_else(|| parts.extensions.get::<I18n>());

        let locale = match i18n {
            Some(i18n) => negotiate(i18n, override_tag.as_deref(), &preferences),
            None => override_tag
                .as_deref()
                .map(primary)
                .or_else(|| best_primary(&preferences))
                .unwrap_or("en")
                .to_owned(),
        };
        Ok(Self(locale))
    }
}

fn parse<'a>(values: impl IntoIterator<Item = &'a str>) -> Vec<Preference> {
    let mut seen = HashSet::new();
    let mut ranges: Vec<_> = values
        .into_iter()
        .flat_map(|value| value.split(','))
        .enumerate()
        .filter_map(|(position, field)| {
            let (tag, quality) = match field.split_once(';') {
                Some((tag, parameter)) => {
                    let (name, value) = parameter.trim().split_once('=')?;
                    if !name.eq_ignore_ascii_case("q") {
                        return None;
                    }
                    (tag.trim(), parse_quality(value)?)
                }
                None => (field.trim(), 1000),
            };
            if tag != "*" && !valid_tag(tag) {
                return None;
            }
            let tag = tag.to_ascii_lowercase();
            seen.insert(tag.clone()).then_some(Preference {
                tag,
                quality,
                position,
            })
        })
        .collect();
    ranges.sort_by_key(|range| Reverse(range.quality));
    ranges
}

fn parse_quality(value: &str) -> Option<u16> {
    let (integer, fraction) = value.split_once('.').unwrap_or((value, ""));
    if fraction.len() > 3 || !fraction.bytes().all(|digit| digit.is_ascii_digit()) {
        return None;
    }
    match integer {
        "0" => {
            let fraction_value = fraction.parse::<u16>().unwrap_or(0);
            Some(fraction_value * 10u16.pow(3 - fraction.len() as u32))
        }
        "1" if fraction.bytes().all(|digit| digit == b'0') => Some(1000),
        _ => None,
    }
}

fn valid_tag(tag: &str) -> bool {
    let mut parts = tag.split('-');
    let first = parts.next().unwrap_or_default();
    (1..=8).contains(&first.len())
        && first
            .bytes()
            .all(|character| character.is_ascii_alphabetic())
        && parts.all(|part| {
            (1..=8).contains(&part.len())
                && part
                    .bytes()
                    .all(|character| character.is_ascii_alphanumeric())
        })
}

fn matches_range(range: &str, tag: &str) -> bool {
    range == tag
        || tag
            .strip_prefix(range)
            .is_some_and(|rest| rest.starts_with('-'))
}

fn best_primary(preferences: &[Preference]) -> Option<&str> {
    preferences
        .iter()
        .find(|range| range.quality > 0 && range.tag != "*")
        .map(|range| primary(&range.tag))
}

fn governing_range<'a>(preferences: &'a [Preference], candidate: &str) -> Option<&'a Preference> {
    preferences
        .iter()
        .filter(|range| range.tag != "*" && matches_range(&range.tag, candidate))
        .max_by_key(|range| (range.tag.len(), Reverse(range.position)))
}

fn lookup<'a>(
    catalogs: &[&'a str],
    range: &str,
    available: impl Fn(&str) -> bool,
) -> Option<&'a str> {
    for parent in parents(range) {
        if let Some(exact) = catalogs
            .iter()
            .copied()
            .find(|tag| *tag == parent && available(tag))
        {
            return Some(exact);
        }
        if let Some(variant) = catalogs
            .iter()
            .copied()
            .find(|tag| matches_range(parent, tag) && available(tag))
        {
            return Some(variant);
        }
    }
    None
}

fn negotiate(i18n: &I18n, override_tag: Option<&str>, preferences: &[Preference]) -> String {
    let mut catalogs: Vec<_> = i18n.catalogs.keys().map(String::as_str).collect();
    catalogs.sort_unstable();
    let configured = normalize(&i18n.locale);
    let fallback = normalize(&i18n.fallback_locale);
    let default = lookup(&catalogs, &configured, |_| true)
        .or_else(|| lookup(&catalogs, &fallback, |_| true))
        .or_else(|| catalogs.first().copied());

    if let Some(tag) = override_tag.and_then(|tag| lookup(&catalogs, tag, |_| true)) {
        return tag.to_owned();
    }

    for preference in preferences.iter().filter(|range| range.quality > 0) {
        let selected = if preference.tag == "*" {
            let available = |candidate: &&str| governing_range(preferences, candidate).is_none();
            default
                .filter(available)
                .or_else(|| catalogs.iter().copied().find(available))
        } else {
            lookup(&catalogs, &preference.tag, |candidate| {
                governing_range(preferences, candidate).is_none_or(|owner| {
                    owner.quality > 0 && matches_range(&owner.tag, &preference.tag)
                })
            })
        };
        if let Some(selected) = selected {
            return selected.to_owned();
        }
    }

    default.unwrap_or(&configured).to_owned()
}

#[cfg(test)]
pub(super) fn parse_accept_language(value: &str) -> String {
    best_primary(&parse([value])).unwrap_or("en").to_owned()
}
