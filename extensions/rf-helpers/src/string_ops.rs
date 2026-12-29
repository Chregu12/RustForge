//! UTF-8 helpers. Character positions use extended grapheme clusters, so
//! accents, flags, and emoji joined with a zero-width joiner stay together.
use super::{camel, kebab, lcfirst, plural, singular, slug, snake, studly, title, ucfirst};
use base64::{engine::general_purpose::STANDARD, Engine};
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{fmt, ops::Deref};
use unicode_segmentation::UnicodeSegmentation;

fn clusters(s: &str) -> impl DoubleEndedIterator<Item = &str> {
    s.graphemes(true)
}
pub fn length(s: &str) -> usize {
    clusters(s).count()
}
/// Count non-overlapping, literal occurrences. An empty needle has no
/// occurrences. Use `substr` first to select a range of graphemes.
pub fn substr_count(s: &str, needle: &str) -> usize {
    if needle.is_empty() {
        return 0;
    }
    s.matches(needle).count()
}
fn offset(len: usize, start: isize) -> usize {
    if start < 0 {
        len.saturating_sub(start.unsigned_abs())
    } else {
        len.min(start as usize)
    }
}
fn bounds(len: usize, start: isize, count: Option<isize>) -> std::ops::Range<usize> {
    let from = offset(len, start);
    let end = match count {
        None => len,
        Some(n) if n < 0 => len.saturating_sub(n.unsigned_abs()),
        Some(n) => from.saturating_add(n as usize).min(len),
    };
    from..end.max(from)
}
pub fn char_at(s: &str, index: isize) -> Option<&str> {
    if index < 0 {
        clusters(s).rev().nth(index.unsigned_abs() - 1)
    } else {
        clusters(s).nth(index as usize)
    }
}
pub fn substr(s: &str, start: isize, count: Option<isize>) -> String {
    let selected = bounds(length(s), start, count);
    clusters(s)
        .skip(selected.start)
        .take(selected.len())
        .collect()
}
pub fn substr_replace(s: &str, replacement: &str, start: isize, count: Option<isize>) -> String {
    let chars: Vec<_> = clusters(s).collect();
    let range = bounds(chars.len(), start, count);
    format!(
        "{}{replacement}{}",
        chars[..range.start].concat(),
        chars[range.end..].concat()
    )
}
pub fn position(s: &str, needle: &str) -> Option<usize> {
    let at = s.find(needle)?;
    Some(length(&s[..at]))
}
pub fn take(s: &str, n: isize) -> String {
    if n < 0 {
        substr(s, n, None)
    } else {
        substr(s, 0, Some(n))
    }
}
pub fn mask(s: &str, character: &str, start: isize, count: Option<isize>) -> String {
    let Some(mask) = clusters(character).next() else {
        return s.to_owned();
    };
    let range = bounds(length(s), start, count);
    clusters(s)
        .enumerate()
        .map(|(i, c)| if range.contains(&i) { mask } else { c })
        .collect()
}
pub fn initials(s: &str, limit: usize) -> String {
    s.split_whitespace()
        .take(limit)
        .filter_map(|word| clusters(word).next())
        .collect::<String>()
        .to_uppercase()
}
pub fn word_count(s: &str) -> usize {
    s.unicode_words().count()
}
pub fn squish(s: &str) -> String {
    s.split(|c: char| c.is_whitespace() || c == '\u{200b}' || c == '\u{feff}')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}
pub fn lower(s: &str) -> String {
    s.to_lowercase()
}
pub fn upper(s: &str) -> String {
    s.to_uppercase()
}
pub fn ascii(s: &str) -> String {
    deunicode::deunicode(s)
}
pub fn is_ascii(s: &str) -> bool {
    s.is_ascii()
}
pub fn headline(s: &str) -> String {
    title(s)
}
pub fn ucwords(s: &str) -> String {
    s.split_word_bounds().map(ucfirst).collect()
}
pub fn apa(s: &str) -> String {
    let words: Vec<_> = s.split_whitespace().collect();
    words
        .iter()
        .enumerate()
        .map(|(i, word)| {
            let lower = word.to_lowercase();
            if i > 0
                && i + 1 < words.len()
                && !words[i - 1].ends_with([':', '—'])
                && matches!(
                    lower.as_str(),
                    "a" | "an"
                        | "the"
                        | "and"
                        | "or"
                        | "nor"
                        | "but"
                        | "for"
                        | "as"
                        | "at"
                        | "by"
                        | "in"
                        | "of"
                        | "on"
                        | "to"
                        | "up"
                        | "so"
                        | "yet"
                )
            {
                lower
            } else {
                word.split('-').map(ucfirst).collect::<Vec<_>>().join("-")
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}
pub fn ucsplit(s: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    for c in s.chars() {
        if c.is_uppercase() && !current.is_empty() {
            words.push(std::mem::take(&mut current));
        }
        current.push(c);
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}
pub fn counted(s: &str, count: usize) -> String {
    format!(
        "{count} {}",
        if count == 1 { singular(s) } else { plural(s) }
    )
}
pub fn class_basename(s: &str) -> &str {
    s.rsplit("::")
        .next()
        .unwrap_or(s)
        .rsplit('\\')
        .next()
        .unwrap_or(s)
}
pub fn basename(s: &str) -> &str {
    s.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
}
pub fn dirname(s: &str) -> &str {
    s.trim_end_matches(['/', '\\'])
        .rsplit_once(['/', '\\'])
        .map_or(".", |(p, _)| if p.is_empty() { "/" } else { p })
}
pub fn after_last(s: &str, marker: &str) -> String {
    if marker.is_empty() {
        return s.to_string();
    }
    s.rsplit_once(marker)
        .map_or(s, |(_, after)| after)
        .to_owned()
}
pub fn before_last(s: &str, marker: &str) -> String {
    if marker.is_empty() {
        return s.to_string();
    }
    s.rsplit_once(marker)
        .map_or(s, |(before, _)| before)
        .to_owned()
}
pub fn between_first(s: &str, left: &str, right: &str) -> Option<String> {
    let rest = s.split_once(left)?.1;
    Some(rest.split_once(right)?.0.to_owned())
}
pub fn chop_start(s: &str, prefix: &str) -> String {
    s.strip_prefix(prefix).unwrap_or(s).to_owned()
}
pub fn chop_end(s: &str, suffix: &str) -> String {
    s.strip_suffix(suffix).unwrap_or(s).to_owned()
}
pub fn start(s: &str, prefix: &str) -> String {
    if prefix.is_empty() {
        return s.to_owned();
    }
    format!("{prefix}{}", s.trim_start_matches(prefix))
}
pub fn finish(s: &str, suffix: &str) -> String {
    if suffix.is_empty() {
        return s.to_owned();
    }
    format!("{}{suffix}", s.trim_end_matches(suffix))
}
pub fn wrap(s: &str, before: &str, after: &str) -> String {
    format!("{before}{s}{after}")
}
pub fn unwrap(s: &str, before: &str, after: &str) -> String {
    let rest = s.strip_prefix(before).unwrap_or(s);
    rest.strip_suffix(after).unwrap_or(rest).to_owned()
}
pub fn deduplicate(s: &str, token: &str) -> String {
    if token.is_empty() {
        return s.to_owned();
    }
    let mut out = String::new();
    let mut at = 0;
    for (pos, m) in s.match_indices(token) {
        if pos > at {
            out.push_str(&s[at..pos]);
        }
        if pos != at || at == 0 {
            out.push_str(m);
        }
        at = pos + m.len();
    }
    out.push_str(&s[at..]);
    out
}
fn padding(n: usize, fill: &str) -> String {
    fill.graphemes(true).cycle().take(n).collect()
}
pub fn pad_both(s: &str, width: usize, fill: &str) -> String {
    let add = width.saturating_sub(length(s));
    wrap(s, &padding(add / 2, fill), &padding(add - add / 2, fill))
}
pub fn pad_left(s: &str, width: usize, fill: &str) -> String {
    format!("{}{s}", padding(width.saturating_sub(length(s)), fill))
}
pub fn pad_right(s: &str, width: usize, fill: &str) -> String {
    format!("{s}{}", padding(width.saturating_sub(length(s)), fill))
}
pub fn replace_start(s: &str, marker: &str, replacement: &str) -> String {
    s.strip_prefix(marker)
        .map_or_else(|| s.to_owned(), |r| format!("{replacement}{r}"))
}
pub fn replace_end(s: &str, marker: &str, replacement: &str) -> String {
    s.strip_suffix(marker)
        .map_or_else(|| s.to_owned(), |r| format!("{r}{replacement}"))
}
pub fn replace_array(s: &str, marker: &str, values: &[&str]) -> String {
    if marker.is_empty() {
        return s.to_owned();
    }
    let mut parts = s.split(marker);
    let mut out = parts.next().unwrap_or_default().to_owned();
    for (i, part) in parts.enumerate() {
        out.push_str(values.get(i).unwrap_or(&marker));
        out.push_str(part);
    }
    out
}
pub fn remove(s: &str, tokens: &[&str]) -> String {
    tokens
        .iter()
        .fold(s.to_string(), |value, x| value.replace(x, ""))
}
/// Replace original tokens once, preferring the longest at any position.
pub fn swap(s: &str, map: &[(&str, &str)]) -> String {
    let mut input = s;
    let mut out = String::new();
    while !input.is_empty() {
        if let Some((from, to)) = map
            .iter()
            .filter(|(k, _)| !k.is_empty() && input.starts_with(k))
            .max_by_key(|(k, _)| k.len())
        {
            out.push_str(to);
            input = &input[from.len()..];
        } else if let Some(c) = input.chars().next() {
            out.push(c);
            input = &input[c.len_utf8()..];
        }
    }
    out
}
pub fn excerpt(s: &str, phrase: &str, radius: usize, omission: &str) -> Option<String> {
    let start = s.find(phrase)?;
    let (before, rest) = s.split_at(start);
    let after = &rest[phrase.len()..];
    let left_count = length(before);
    let mut out = String::new();
    if left_count > radius {
        out.push_str(omission);
    }
    out.extend(clusters(before).skip(left_count.saturating_sub(radius)));
    out.push_str(phrase);
    out.extend(clusters(after).take(radius));
    if length(after) > radius {
        out.push_str(omission);
    }
    Some(out)
}

pub fn is(pattern: &str, s: &str) -> bool {
    let escaped = regex::escape(pattern).replace(r"\*", ".*");
    Regex::new(&format!(r"(?s)\A{escaped}\z")).is_ok_and(|p| p.is_match(s))
}
pub fn is_blank(s: &str) -> bool {
    s.trim().is_empty()
}
pub fn is_json(s: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(s).is_ok()
}
pub fn is_uuid(s: &str) -> bool {
    s.len() == 36 && uuid::Uuid::try_parse(s).is_ok()
}
pub fn is_ulid(s: &str) -> bool {
    s.len() == 26 && matches!(s.as_bytes()[0], b'0'..=b'7') && ulid::Ulid::from_string(s).is_ok()
}
pub fn is_url(s: &str) -> bool {
    !s.contains('\\')
        && !s.chars().any(char::is_whitespace)
        && url::Url::parse(s).is_ok_and(|url| {
            matches!(url.scheme(), "http" | "https")
                && url.host().is_some()
                && url.username().is_empty()
                && url.password().is_none()
        })
}
pub fn to_uri(s: &str) -> Result<http::Uri, http::uri::InvalidUri> {
    s.parse()
}
pub fn uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}
pub fn uuid7() -> String {
    uuid::Uuid::now_v7().to_string()
}
pub fn ulid() -> String {
    ulid::Ulid::new().to_string()
}
pub fn to_base64(data: impl AsRef<[u8]>) -> String {
    STANDARD.encode(data)
}
pub fn from_base64(s: &str) -> Result<Vec<u8>, base64::DecodeError> {
    STANDARD.decode(s)
}
/// SHA-256 content digest. For passwords use the framework's Hash facade.
pub fn hash(s: &str) -> String {
    format!("{:x}", Sha256::digest(s.as_bytes()))
}
pub fn is_match(pattern: &str, s: &str) -> Result<bool, regex::Error> {
    Ok(Regex::new(pattern)?.is_match(s))
}
/// Replace successive regex matches with literal values. Leave unused
/// matches unchanged. Dollar signs and backslashes in data stay literal.
pub fn preg_replace_array(
    pattern: &str,
    replacements: &[&str],
    subject: &str,
) -> Result<String, regex::Error> {
    let mut output = String::with_capacity(subject.len());
    let mut end = 0;
    for (found, replacement) in Regex::new(pattern)?.find_iter(subject).zip(replacements) {
        output.push_str(&subject[end..found.start()]);
        output.push_str(replacement);
        end = found.end();
    }
    output.push_str(&subject[end..]);
    Ok(output)
}

pub use matches as r#match;
pub fn matches(pattern: &str, s: &str) -> Result<Option<String>, regex::Error> {
    Ok(Regex::new(pattern)?
        .captures(s)
        .and_then(|c| c.get(1).or_else(|| c.get(0)).map(|v| v.as_str().to_owned())))
}
pub fn match_all(pattern: &str, s: &str) -> Result<Vec<String>, regex::Error> {
    Ok(Regex::new(pattern)?
        .captures_iter(s)
        .filter_map(|c| c.get(1).or_else(|| c.get(0)).map(|v| v.as_str().to_owned()))
        .collect())
}
pub fn scan(pattern: &str, s: &str) -> Result<Vec<Option<String>>, regex::Error> {
    Ok(Regex::new(pattern)?
        .captures(s)
        .map(|found| {
            found
                .iter()
                .skip(1)
                .map(|v| v.map(|m| m.as_str().to_string()))
                .collect()
        })
        .unwrap_or_default())
}
pub fn replace_matches(pattern: &str, replacement: &str, s: &str) -> Result<String, regex::Error> {
    Ok(Regex::new(pattern)?
        .replace_all(s, replacement)
        .into_owned())
}
pub fn split(pattern: &str, s: &str) -> Result<Vec<String>, regex::Error> {
    Ok(Regex::new(pattern)?.split(s).map(str::to_string).collect())
}
/// HTML is sanitized after parsing, including HTML embedded in Markdown.
pub fn markdown(source: &str) -> String {
    use pulldown_cmark::{html::push_html, Options, Parser};
    let parser = Parser::new_ext(
        source,
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS,
    );
    let mut html = String::new();
    push_html(&mut html, parser);
    ammonia::clean(&html)
}
pub fn inline_markdown(source: &str) -> String {
    let html = markdown(source);
    let inner = html.trim();
    match inner
        .strip_prefix("<p>")
        .and_then(|v| v.strip_suffix("</p>"))
    {
        Some(p) if !p.contains("</p>") => p.to_owned(),
        _ => inner.to_owned(),
    }
}
pub fn strip_tags(source: &str) -> String {
    ammonia::Builder::empty().clean(source).to_string()
}

/// Escape text for an HTML text node or a quoted attribute value.
/// This does not validate URLs, JavaScript, or CSS.
pub fn e(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#039;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

/// HTML intentionally marked for literal output by application code.
/// No deserializer is provided. Do not mark untrusted content as HTML.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HtmlString(String);

impl HtmlString {
    pub fn as_html(&self) -> &str {
        &self.0
    }

    pub fn into_html(self) -> String {
        self.0
    }
}

impl fmt::Display for HtmlString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(transparent)]
pub struct Stringable(String);
pub fn of(s: impl Into<String>) -> Stringable {
    Stringable(s.into())
}
impl Deref for Stringable {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}
impl AsRef<str> for Stringable {
    fn as_ref(&self) -> &str {
        &self.0
    }
}
impl From<Stringable> for String {
    fn from(value: Stringable) -> Self {
        value.0
    }
}
impl fmt::Display for Stringable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

macro_rules! transforms{
    ($($name:ident),* $(,)?)=>{$(
        pub fn $name(self)->Self{Self($name(&self.0))}
    )*}
}
macro_rules! guard {
    ($name:ident,$test:expr) => {
        pub fn $name(self, f: impl FnOnce(Self) -> Self) -> Self {
            let yes = ($test)(&self.0);
            self.when(yes, f)
        }
    };
    ($name:ident,$test:expr,$ty:ty) => {
        pub fn $name(self, value: $ty, f: impl FnOnce(Self) -> Self) -> Self {
            let yes = ($test)(&self.0, value);
            self.when(yes, f)
        }
    };
}
impl Stringable {
    /// Mark trusted HTML for literal output. This operation does not sanitize
    /// the input. For plain text call `escaped` before this method.
    pub fn to_html_string(self) -> HtmlString {
        HtmlString(self.0)
    }
    pub fn escaped(self) -> Self {
        Self(e(&self.0))
    }
    pub fn ucsplit(&self) -> Vec<String> {
        ucsplit(&self.0)
    }
    pub fn is_match(&self, pattern: &str) -> Result<bool, regex::Error> {
        is_match(pattern, &self.0)
    }
    pub fn r#match(&self, pattern: &str) -> Result<Option<String>, regex::Error> {
        self.matches(pattern)
    }
    pub fn substr_count(&self, needle: &str) -> usize {
        substr_count(&self.0, needle)
    }
    transforms!(
        ascii,
        apa,
        camel,
        headline,
        kebab,
        lower,
        upper,
        slug,
        snake,
        squish,
        studly,
        title,
        ucfirst,
        lcfirst,
        ucwords,
        singular,
        plural,
        hash,
        markdown,
        inline_markdown,
        strip_tags
    );
    pub fn value(self) -> String {
        self.0
    }
    pub fn length(&self) -> usize {
        length(&self.0)
    }
    pub fn char_at(&self, i: isize) -> Option<&str> {
        char_at(&self.0, i)
    }
    pub fn append(mut self, s: &str) -> Self {
        self.0.push_str(s);
        self
    }
    pub fn prepend(mut self, s: &str) -> Self {
        self.0.insert_str(0, s);
        self
    }
    pub fn new_line(self, n: usize) -> Self {
        self.append(&"\n".repeat(n))
    }
    pub fn trim(self) -> Self {
        Self(self.0.trim().to_string())
    }
    pub fn ltrim(self) -> Self {
        Self(self.0.trim_start().to_string())
    }
    pub fn rtrim(self) -> Self {
        Self(self.0.trim_end().to_string())
    }
    pub fn before(self, marker: &str) -> Self {
        Self(super::before(&self.0, marker))
    }
    pub fn after(self, marker: &str) -> Self {
        Self(super::after(&self.0, marker))
    }
    pub fn before_last(self, marker: &str) -> Self {
        Self(before_last(&self.0, marker))
    }
    pub fn after_last(self, marker: &str) -> Self {
        Self(after_last(&self.0, marker))
    }
    pub fn between(self, left: &str, right: &str) -> Option<Self> {
        super::between(&self.0, left, right).map(Self)
    }
    pub fn start(self, s: &str) -> Self {
        Self(start(&self.0, s))
    }
    pub fn finish(self, s: &str) -> Self {
        Self(finish(&self.0, s))
    }
    pub fn replace(self, from: &str, to: &str) -> Self {
        Self(self.0.replace(from, to))
    }
    pub fn replace_first(self, from: &str, to: &str) -> Self {
        Self(super::replace_first(&self.0, from, to))
    }
    pub fn replace_last(self, from: &str, to: &str) -> Self {
        Self(super::replace_last(&self.0, from, to))
    }
    pub fn replace_matches(self, pattern: &str, replacement: &str) -> Result<Self, regex::Error> {
        replace_matches(pattern, replacement, &self.0).map(Self)
    }
    pub fn explode(&self, token: &str) -> Vec<&str> {
        self.0.split(token).collect()
    }
    pub fn limit(self, n: usize, end: &str) -> Self {
        Self(super::limit(&self.0, n, end))
    }
    pub fn words(self, n: usize, end: &str) -> Self {
        Self(super::words(&self.0, n, end))
    }
    pub fn substr(self, start: isize, count: Option<isize>) -> Self {
        Self(substr(&self.0, start, count))
    }
    pub fn take(self, n: isize) -> Self {
        Self(take(&self.0, n))
    }
    pub fn mask(self, token: &str, at: isize, n: Option<isize>) -> Self {
        Self(mask(&self.0, token, at, n))
    }
    pub fn pad_both(self, width: usize, fill: &str) -> Self {
        Self(pad_both(&self.0, width, fill))
    }
    pub fn pad_left(self, width: usize, fill: &str) -> Self {
        Self(pad_left(&self.0, width, fill))
    }
    pub fn pad_right(self, width: usize, fill: &str) -> Self {
        Self(pad_right(&self.0, width, fill))
    }
    pub fn wrap(self, a: &str, b: &str) -> Self {
        Self(wrap(&self.0, a, b))
    }
    pub fn unwrap(self, a: &str, b: &str) -> Self {
        Self(unwrap(&self.0, a, b))
    }
    pub fn is_blank(&self) -> bool {
        is_blank(&self.0)
    }
    pub fn is_json(&self) -> bool {
        is_json(&self.0)
    }
    pub fn is_uuid(&self) -> bool {
        is_uuid(&self.0)
    }
    pub fn is_ulid(&self) -> bool {
        is_ulid(&self.0)
    }
    pub fn is_url(&self) -> bool {
        is_url(&self.0)
    }
    pub fn is(&self, pattern: &str) -> bool {
        is(pattern, &self.0)
    }
    pub fn test(&self, pattern: &str) -> Result<bool, regex::Error> {
        is_match(pattern, &self.0)
    }
    pub fn to_base64(&self) -> String {
        to_base64(self.0.as_bytes())
    }
    pub fn pipe<R>(self, f: impl FnOnce(Self) -> R) -> R {
        f(self)
    }
    pub fn tap(self, f: impl FnOnce(&str)) -> Self {
        f(&self.0);
        self
    }
    pub fn when(self, test: bool, f: impl FnOnce(Self) -> Self) -> Self {
        if test {
            f(self)
        } else {
            self
        }
    }
    pub fn when_test(
        self,
        pattern: &str,
        f: impl FnOnce(Self) -> Self,
    ) -> Result<Self, regex::Error> {
        let valid = self.test(pattern)?;
        Ok(self.when(valid, f))
    }
    guard!(when_empty, str::is_empty);
    guard!(when_not_empty, |s: &str| !s.is_empty());
    guard!(when_is_ascii, str::is_ascii);
    guard!(when_is_ulid, is_ulid);
    guard!(when_is_uuid, is_uuid);
    guard!(when_exactly, |s: &str, p: &str| s == p, &str);
    guard!(when_not_exactly, |s: &str, p: &str| s != p, &str);
    guard!(when_contains, super::contains, &str);
    guard!(when_contains_all, super::contains_all, &[&str]);
    guard!(when_starts_with, super::starts_with, &str);
    guard!(when_ends_with, super::ends_with, &str);
    guard!(
        when_doesnt_start_with,
        |s: &str, p: &str| !s.starts_with(p),
        &str
    );
    guard!(
        when_doesnt_end_with,
        |s: &str, p: &str| !s.ends_with(p),
        &str
    );
    guard!(when_is, |s: &str, p: &str| is(p, s), &str);
}

pub use rf_encryption::{EncryptionError, Encryptor, KeyRing};

pub fn encrypt(s: &str, keys: &KeyRing) -> Result<String, EncryptionError> {
    keys.encrypt(s)
}
pub fn decrypt(s: &str, keys: &KeyRing) -> Result<String, EncryptionError> {
    keys.decrypt(s)
}
pub fn transliterate(s: &str) -> String {
    ascii(s)
}
pub fn plural_studly(s: &str) -> String {
    let at = s
        .char_indices()
        .rfind(|(_, c)| c.is_uppercase())
        .map_or(0, |(i, _)| i);
    format!("{}{}", &s[..at], plural(&s[at..]))
}
pub fn does_not_contain(s: &str, part: &str) -> bool {
    !super::contains(s, part)
}
pub use does_not_contain as doesnt_contain;
pub fn doesnt_start_with(s: &str, prefix: &str) -> bool {
    !s.starts_with(prefix)
}
pub fn doesnt_end_with(s: &str, suffix: &str) -> bool {
    !s.ends_with(suffix)
}
pub fn is_not_blank(s: &str) -> bool {
    !is_blank(s)
}
pub fn is_empty(s: &str) -> bool {
    s.is_empty()
}
pub fn is_not_empty(s: &str) -> bool {
    !s.is_empty()
}
pub fn exactly(s: &str, other: &str) -> bool {
    s == other
}
pub fn repeat(s: &str, n: usize) -> String {
    s.repeat(n)
}
pub fn reverse(s: &str) -> String {
    clusters(s).rev().collect()
}
pub fn replace(s: &str, from: &str, to: &str) -> String {
    s.replace(from, to)
}
pub fn trim(s: &str) -> String {
    s.trim().to_owned()
}
pub fn ltrim(s: &str) -> String {
    s.trim_start().to_owned()
}
pub fn rtrim(s: &str) -> String {
    s.trim_end().to_owned()
}
pub fn word_wrap(s: &str, width: usize, separator: &str, cut: bool) -> String {
    if width == 0 {
        return s.to_owned();
    }
    let mut out = String::new();
    let mut col = 0usize;
    for (line_idx, line) in s.split('\n').enumerate() {
        if line_idx > 0 {
            out.push('\n');
            col = 0;
        }
        for word in line.split_whitespace() {
            if col > 0 {
                if col.saturating_add(length(word)) >= width {
                    out.push_str(separator);
                    col = 0;
                } else {
                    out.push(' ');
                    col += 1;
                }
            }
            for unit in clusters(word) {
                if cut && col >= width {
                    out.push_str(separator);
                    col = 0;
                }
                out.push_str(unit);
                col += 1;
            }
        }
    }
    out
}
pub fn uuid_for_sorting() -> String {
    uuid7()
}
pub fn ordered_uuid() -> String {
    uuid7()
}

/// Builds an alphanumeric password with optional symbols and spaces.
/// Empty character classes return `None`. Generation uses the crate's OS-seeded RNG.
pub fn password(
    length: usize,
    letters: bool,
    numbers: bool,
    symbols: bool,
    spaces: bool,
) -> Option<String> {
    use rand::seq::SliceRandom;
    let mut alphabet = Vec::new();
    if letters {
        alphabet.extend_from_slice(b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ");
    }
    if numbers {
        alphabet.extend_from_slice(b"0123456789");
    }
    if symbols {
        alphabet.extend_from_slice(b"!#$%&()*+,-./:;<=>?@[]^_{|}~");
    }
    if spaces {
        alphabet.push(b' ');
    }
    if alphabet.is_empty() {
        return None;
    }
    let mut rng = rand::thread_rng();
    let mut result = String::new();
    result.try_reserve_exact(length).ok()?;
    for _ in 0..length {
        result.push(*alphabet.choose(&mut rng)? as char);
    }
    Some(result)
}

impl Stringable {
    transforms!(reverse, transliterate, plural_studly);
    pub fn encrypt(&self, keys: &KeyRing) -> Result<Self, EncryptionError> {
        encrypt(&self.0, keys).map(Self)
    }
    pub fn decrypt(&self, keys: &KeyRing) -> Result<Self, EncryptionError> {
        decrypt(&self.0, keys).map(Self)
    }
    pub fn initials(&self, limit: usize) -> String {
        initials(&self.0, limit)
    }
    pub fn position(&self, needle: &str) -> Option<usize> {
        position(&self.0, needle)
    }
    pub fn word_count(&self) -> usize {
        word_count(&self.0)
    }
    pub fn contains_all(&self, parts: &[&str]) -> bool {
        super::contains_all(&self.0, parts)
    }
    pub fn doesnt_contain(&self, part: &str) -> bool {
        does_not_contain(&self.0, part)
    }
    pub fn doesnt_start_with(&self, part: &str) -> bool {
        doesnt_start_with(&self.0, part)
    }
    pub fn doesnt_end_with(&self, part: &str) -> bool {
        doesnt_end_with(&self.0, part)
    }
    pub fn is_not_blank(&self) -> bool {
        is_not_blank(&self.0)
    }
    pub fn is_not_empty(&self) -> bool {
        is_not_empty(&self.0)
    }
    pub fn exactly(&self, s: &str) -> bool {
        self.0 == s
    }
    pub fn scan(&self, pattern: &str) -> Result<Vec<Option<String>>, regex::Error> {
        scan(pattern, &self.0)
    }
    pub fn matches(&self, pattern: &str) -> Result<Option<String>, regex::Error> {
        matches(pattern, &self.0)
    }
    pub fn match_all(&self, pattern: &str) -> Result<Vec<String>, regex::Error> {
        match_all(pattern, &self.0)
    }
    pub fn split(&self, pattern: &str) -> Result<Vec<String>, regex::Error> {
        split(pattern, &self.0)
    }
    pub fn to_uri(&self) -> Result<http::Uri, http::uri::InvalidUri> {
        to_uri(&self.0)
    }
    pub fn from_base64(&self) -> Result<Vec<u8>, base64::DecodeError> {
        from_base64(&self.0)
    }
    pub fn between_first(self, a: &str, b: &str) -> Option<Self> {
        between_first(&self.0, a, b).map(Self)
    }
    pub fn excerpt(&self, phrase: &str, radius: usize, omission: &str) -> Option<Self> {
        excerpt(&self.0, phrase, radius, omission).map(Self)
    }
    pub fn basename(&self) -> &str {
        basename(&self.0)
    }
    pub fn dirname(&self) -> &str {
        dirname(&self.0)
    }
    pub fn class_basename(&self) -> &str {
        class_basename(&self.0)
    }
    pub fn chop_start(self, prefix: &str) -> Self {
        Self(chop_start(&self.0, prefix))
    }
    pub fn chop_end(self, suffix: &str) -> Self {
        Self(chop_end(&self.0, suffix))
    }
    pub fn deduplicate(self, token: &str) -> Self {
        Self(deduplicate(&self.0, token))
    }
    pub fn remove(self, tokens: &[&str]) -> Self {
        Self(remove(&self.0, tokens))
    }
    pub fn repeat(self, n: usize) -> Self {
        Self(self.0.repeat(n))
    }
    pub fn counted(self, n: usize) -> Self {
        Self(counted(&self.0, n))
    }
    pub fn word_wrap(self, n: usize, sep: &str, cut: bool) -> Self {
        Self(word_wrap(&self.0, n, sep, cut))
    }
    pub fn replace_array(self, marker: &str, items: &[&str]) -> Self {
        Self(replace_array(&self.0, marker, items))
    }
    pub fn replace_start(self, marker: &str, replacement: &str) -> Self {
        Self(replace_start(&self.0, marker, replacement))
    }
    pub fn replace_end(self, marker: &str, replacement: &str) -> Self {
        Self(replace_end(&self.0, marker, replacement))
    }
    pub fn substr_replace(self, replacement: &str, start: isize, count: Option<isize>) -> Self {
        Self(substr_replace(&self.0, replacement, start, count))
    }
    pub fn swap(self, map: &[(&str, &str)]) -> Self {
        Self(swap(&self.0, map))
    }
}
