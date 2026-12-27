//! Normalization and parent lookup shared by HTTP and translation catalogs.

pub(crate) fn normalize(locale: &str) -> String {
    let mut locale = locale.replace('_', "-");
    locale.make_ascii_lowercase();
    locale
}

pub(crate) fn parents(tag: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(tag), |tag| {
        let (parent, _) = tag.rsplit_once('-')?;
        // RFC 4647 lookup drops the singleton that introduces an extension
        // when truncation removes the final subtag of that extension.
        match parent.rsplit_once('-') {
            Some((base, singleton)) if singleton.len() == 1 => Some(base),
            _ => Some(parent),
        }
    })
}

pub(crate) fn primary(locale: &str) -> &str {
    locale.split(['-', '_']).next().unwrap_or(locale)
}
