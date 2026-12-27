//! Internationalization (i18n) System for RustForge
//!
//! This crate provides multi-language support with translation management,
//! including JSON catalogs, Handlebars interpolation, pluralization, locale
//! fallback, and (behind the `axum` Cargo feature) an axum-0.8
//! `Accept-Language` extractor for per-request locale negotiation.
//!
//! # Axum integration (opt-in)
//!
//! Enable the `axum` feature to get the [`AcceptLanguage`] extractor:
//!
//! ```toml
//! [dependencies]
//! rf-i18n = { path = "...", features = ["axum"] }
//! ```
//!
//! ```rust
//! # #[cfg(feature = "axum")]
//! # fn router() -> axum::Router {
//! use std::sync::Arc;
//! use axum::{http::HeaderMap, routing::get, Router, Extension};
//! use rf_i18n::{I18n, AcceptLanguage};
//!
//! async fn hello(language: AcceptLanguage, Extension(i18n): Extension<Arc<I18n>>) -> (HeaderMap, String) {
//!     let local = i18n.for_locale(&language.0);
//!     (language.response_headers(), local.trans("Hello!", None))
//! }
//!
//! let i18n = Arc::new(I18n::new("en"));
//! Router::new().route("/hello", get(hello)).layer(Extension(i18n))
//! # }
//! ```

mod catalog_files;
pub use catalog_files::LanguagePackage;
#[cfg(feature = "intl")]
mod intl;
#[cfg(feature = "intl")]
pub use intl::NumberChoice;
mod laravel;
mod locale;
mod plural;

use handlebars::Handlebars;
use locale::{normalize, parents, primary};
use serde_json::{Map, Value};
use std::{collections::HashMap, sync::Arc};
use thiserror::Error;

/// i18n errors
#[derive(Debug, Error)]
pub enum I18nError {
    #[error("Translation not found: {0}")]
    TranslationNotFound(String),

    #[error("Locale not found: {0}")]
    LocaleNotFound(String),

    #[error("Parse error: {0}")]
    ParseError(String),

    #[error("Template error: {0}")]
    TemplateError(String),
}

pub type I18nResult<T> = Result<T, I18nError>;

/// Pluralization rules
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluralRule {
    Zero,
    One,
    Two,
    Few,
    Many,
    Other,
}

impl PluralRule {
    /// Get plural rule for English-family languages (en, es, it, pt, …)
    pub fn for_english(count: i64) -> Self {
        let count = count.unsigned_abs();
        if count == 0 {
            PluralRule::Zero
        } else if count == 1 {
            PluralRule::One
        } else {
            PluralRule::Other
        }
    }

    /// Get plural rule for German-family languages (de, nl, …)
    pub fn for_german(count: i64) -> Self {
        if count.unsigned_abs() == 1 {
            PluralRule::One
        } else {
            PluralRule::Other
        }
    }

    /// Get plural rule for French-family languages (fr, pt-BR, …)
    pub fn for_french(count: i64) -> Self {
        if count.unsigned_abs() <= 1 {
            PluralRule::One
        } else {
            PluralRule::Other
        }
    }

    /// Get plural rule for Slavic languages (ru, uk, be, …) per CLDR.
    ///
    /// Forms: one / few / many. There is no "other" for integers in these
    /// locales; "many" covers the residual category.
    pub fn for_slavic(count: i64) -> Self {
        let n = count.unsigned_abs();
        if n % 10 == 1 && n % 100 != 11 {
            PluralRule::One
        } else if (2..=4).contains(&(n % 10)) && !(12..=14).contains(&(n % 100)) {
            PluralRule::Few
        } else {
            PluralRule::Many
        }
    }

    /// Get plural rule for Arabic (ar) per CLDR.
    ///
    /// Forms: zero / one / two / few / many / other.
    pub fn for_arabic(count: i64) -> Self {
        let n = count.unsigned_abs();
        if n == 0 {
            PluralRule::Zero
        } else if n == 1 {
            PluralRule::One
        } else if n == 2 {
            PluralRule::Two
        } else if (3..=10).contains(&(n % 100)) {
            PluralRule::Few
        } else if (11..=99).contains(&(n % 100)) {
            PluralRule::Many
        } else {
            PluralRule::Other
        }
    }

    /// Get plural rule key suitable for use as a catalog sub-key
    pub fn key(&self) -> &'static str {
        match self {
            PluralRule::Zero => "zero",
            PluralRule::One => "one",
            PluralRule::Two => "two",
            PluralRule::Few => "few",
            PluralRule::Many => "many",
            PluralRule::Other => "other",
        }
    }
}

/// Translation catalog
#[derive(Debug, Clone)]
pub struct TranslationCatalog {
    locale: String,
    translations: HashMap<String, Value>,
    literal_translations: HashMap<String, Value>,
}

impl TranslationCatalog {
    pub fn new(locale: impl Into<String>) -> Self {
        Self {
            locale: locale.into(),
            translations: HashMap::new(),
            literal_translations: HashMap::new(),
        }
    }

    /// Load translations from JSON
    pub fn load_json(mut self, json: &str) -> I18nResult<Self> {
        let data: HashMap<String, Value> =
            serde_json::from_str(json).map_err(|e| I18nError::ParseError(e.to_string()))?;

        self.translations = data;
        Ok(self)
    }

    /// Add a translation
    pub fn add(mut self, key: impl Into<String>, value: Value) -> Self {
        self.translations.insert(key.into(), value);
        self
    }

    /// Get a translation (supports dot-separated nested keys like `"messages.welcome"`)
    pub fn get(&self, key: &str) -> Option<&Value> {
        if let Some(exact) = self
            .literal_translations
            .get(key)
            .or_else(|| self.translations.get(key))
        {
            return Some(exact);
        }
        let (group, mut rest) = key.split_once('.')?;
        let mut current = self.translations.get(group)?;
        loop {
            if let Some(exact) = current.get(rest) {
                return Some(exact);
            }
            let (segment, tail) = rest.split_once('.')?;
            current = current.get(segment)?;
            rest = tail;
        }
    }
}

/// i18n instance
///
/// Cheaply [`Clone`]-able — the translation catalogs live behind an [`Arc`] so
/// cloning copies the [`Arc`] pointer, not the catalog data. This makes it
/// ergonomic to share a single configured instance via `Arc<I18n>` and obtain
/// a lightweight per-request view with [`I18n::for_locale`].
#[derive(Clone)]
pub struct I18n {
    locale: String,
    fallback_locale: String,
    catalogs: Arc<HashMap<String, TranslationCatalog>>,
    handlebars: Arc<Handlebars<'static>>,
}

impl I18n {
    /// Create a new i18n instance with the given default locale
    pub fn new(locale: impl Into<String>) -> Self {
        Self {
            locale: locale.into(),
            fallback_locale: "en".to_string(),
            catalogs: Arc::new(HashMap::new()),
            handlebars: Arc::new(Handlebars::new()),
        }
    }

    /// Set fallback locale (used when a key is absent in the current locale)
    pub fn fallback(mut self, locale: impl Into<String>) -> Self {
        self.fallback_locale = locale.into();
        self
    }

    /// Add a translation catalog
    pub fn add_catalog(mut self, catalog: TranslationCatalog) -> Self {
        Arc::make_mut(&mut self.catalogs).insert(normalize(&catalog.locale), catalog);
        self
    }

    /// Get the current locale
    pub fn locale(&self) -> &str {
        &self.locale
    }

    /// Set the current locale in place
    pub fn set_locale(&mut self, locale: impl Into<String>) {
        self.locale = locale.into();
    }

    /// Return a cloned view of this `I18n` with a different active locale.
    ///
    /// The catalog data is shared (behind `Arc`) so this clone is cheap.
    /// Typical use: obtain a per-request `I18n` from a shared `Arc<I18n>`
    /// based on the `Accept-Language` header.
    ///
    /// ```rust
    /// use rf_i18n::I18n;
    /// let shared = I18n::new("en");
    /// let local = shared.for_locale("de");
    /// assert_eq!(local.locale(), "de");
    /// assert_eq!(shared.locale(), "en");
    /// ```
    pub fn for_locale(&self, locale: impl Into<String>) -> I18n {
        let mut i = self.clone();
        i.locale = locale.into();
        i
    }

    /// Translate a key, optionally interpolating `data` into the template.
    ///
    /// Handlebars placeholders that are present in the translation but absent
    /// in `data` (or when `data` is `None`) resolve to an empty string rather
    /// than leaking the raw `{{…}}` syntax into the output.
    pub fn t(&self, key: &str, data: Option<Value>) -> I18nResult<String> {
        let translation = self
            .lookup_catalogs()
            .find_map(|(_, catalog)| catalog.get(key))
            .ok_or_else(|| I18nError::TranslationNotFound(key.to_string()))?;
        self.render_translation(translation, data)
    }

    /// Translate with pluralization based on the language of the matching catalog.
    pub fn t_plural(&self, key: &str, count: i64) -> I18nResult<String> {
        let translation = self
            .lookup_catalogs()
            .find_map(|(locale, catalog)| {
                Self::plural_value(catalog, key, plural::category(locale, count))
            })
            .ok_or_else(|| I18nError::TranslationNotFound(key.to_string()))?;
        self.render_translation(translation, Some(serde_json::json!({ "count": count })))
    }

    /// Translate Laravel-style `:name`, `:Name`, and `:NAME` placeholders.
    ///
    /// Missing translations return the key. Missing replacements are preserved.
    /// The result is plain text; escape it at the point where it is inserted into HTML.
    pub fn trans(&self, key: &str, data: Option<Value>) -> String {
        let params = Self::parameters(data);
        let value = self
            .lookup_catalogs()
            .find_map(|(_, catalog)| catalog.get(key));
        match value {
            Some(Value::String(text)) => laravel::replace(text, &params),
            Some(value) => value.to_string(),
            None => laravel::replace(key, &params),
        }
    }

    /// Read a string translation, skipping non-string entries across fallback catalogs.
    pub fn translation_text(&self, key: &str) -> Option<&str> {
        self.lookup_catalogs()
            .find_map(|(_, catalog)| catalog.get(key).and_then(Value::as_str))
    }

    /// Apply Laravel placeholder casing and interpolation to a literal message.
    pub fn replace_placeholders(template: &str, data: &serde_json::Map<String, Value>) -> String {
        laravel::replace(template, data)
    }

    /// Test whether a key exists in the active locale or its fallback chain.
    pub fn has(&self, key: &str) -> bool {
        self.lookup_catalogs()
            .any(|(_, catalog)| catalog.get(key).is_some_and(|value| !value.is_null()))
    }

    /// Test the exact requested locale, without parent or fallback catalogs.
    pub fn has_for_locale(&self, key: &str, locale: &str) -> bool {
        self.catalogs
            .get(&normalize(locale))
            .and_then(|catalog| catalog.get(key))
            .is_some_and(|value| !value.is_null())
    }

    /// Select an integer plural or interval variant and interpolate `:count`.
    ///
    /// Catalogs may contain named plural categories or a pipe-separated string
    /// with exact `{0}`, inclusive `[2,4]`, or unbounded `[5,*]` cases.
    pub fn trans_choice(&self, key: &str, count: i64, data: Option<Value>) -> String {
        self.select_choice(
            key,
            laravel::Count::Integer(count),
            count.into(),
            data,
            Some(count),
        )
    }

    /// Select a numeric interval or a positional plural from a fractional count.
    /// The `intl` feature selects named categories using Unicode CLDR.
    /// Non-finite values return a parse error.
    pub fn trans_choice_decimal(
        &self,
        key: &str,
        count: f64,
        data: Option<Value>,
    ) -> I18nResult<String> {
        let value = serde_json::Number::from_f64(count)
            .ok_or_else(|| I18nError::ParseError("Plural count must be finite".into()))?;
        let integer = (count.fract() == 0.0 && count >= i64::MIN as f64 && count < i64::MAX as f64)
            .then_some(count as i64);
        Ok(self.select_choice(
            key,
            laravel::Count::Decimal(count),
            Value::Number(value),
            data,
            integer,
        ))
    }

    fn select_choice(
        &self,
        key: &str,
        count: laravel::Count,
        count_value: Value,
        data: Option<Value>,
        integer: Option<i64>,
    ) -> String {
        let mut params = Self::parameters(data);
        params.insert("count".into(), count_value);
        for (locale, catalog) in self.lookup_catalogs() {
            match catalog.get(key) {
                Some(Value::String(text)) => {
                    if let Some(choice) = laravel::choice(text, count, locale) {
                        return laravel::replace(choice, &params);
                    }
                }
                _ => {
                    let rule = integer
                        .map(|count| plural::category(locale, count))
                        .unwrap_or_else(|| {
                            #[cfg(feature = "intl")]
                            return intl::fractional_category(locale, &params["count"]);
                            #[cfg(not(feature = "intl"))]
                            PluralRule::Other
                        });
                    if let Some(variant) = Self::plural_value(catalog, key, rule) {
                        return match variant {
                            Value::String(text) => laravel::replace(text, &params),
                            value => value.to_string(),
                        };
                    }
                }
            }
        }
        laravel::replace(
            laravel::choice(key, count, &normalize(&self.locale)).unwrap_or(key),
            &params,
        )
    }

    fn parameters(data: Option<Value>) -> Map<String, Value> {
        match data {
            Some(Value::Object(values)) => values,
            _ => Map::new(),
        }
    }

    fn lookup_catalogs(&self) -> impl Iterator<Item = (&str, &TranslationCatalog)> {
        let current = normalize(&self.locale);
        let fallback = normalize(&self.fallback_locale);
        let mut tags: Vec<String> = parents(&current).map(str::to_owned).collect();
        for parent in parents(&fallback) {
            if !tags.iter().any(|tag| tag == parent) {
                tags.push(parent.to_owned());
            }
        }
        tags.into_iter()
            .filter_map(|tag| self.catalogs.get_key_value(&tag))
            .map(|(tag, catalog)| (tag.as_str(), catalog))
    }

    fn plural_value<'a>(
        catalog: &'a TranslationCatalog,
        key: &str,
        rule: PluralRule,
    ) -> Option<&'a Value> {
        catalog.get(&format!("{key}.{}", rule.key())).or_else(|| {
            (rule != PluralRule::Other)
                .then(|| catalog.get(&format!("{key}.other")))
                .flatten()
        })
    }

    /// Format a date (simplified; for production use chrono with locale formatting)
    pub fn format_date(&self, timestamp: i64, format: &str) -> String {
        match format {
            "short" => format!("{}", timestamp),
            "long" => format!("Date: {}", timestamp),
            _ => format!("{}", timestamp),
        }
    }

    /// Format a number with locale-specific formatting (simplified)
    pub fn format_number(&self, number: f64) -> String {
        match primary(&normalize(&self.locale)) {
            "de" => format!("{:.2}", number).replace('.', ","),
            _ => format!("{:.2}", number),
        }
    }

    /// Format currency
    pub fn format_currency(&self, amount: f64, currency: &str) -> String {
        let formatted = self.format_number(amount);

        match (primary(&normalize(&self.locale)), currency) {
            ("en", "USD") => format!("${}", formatted),
            ("de", "EUR") => format!("{} €", formatted),
            (_, _) => format!("{} {}", formatted, currency),
        }
    }

    /// Render a translation value with Handlebars interpolation.
    ///
    /// Always passes `data` (or an empty object when `None`) through the
    /// Handlebars engine so that unmatched `{{…}}` placeholders resolve to
    /// empty strings rather than leaking raw template syntax into responses.
    fn render_translation(&self, translation: &Value, data: Option<Value>) -> I18nResult<String> {
        match translation {
            Value::String(s) => {
                let ctx = data.unwrap_or_else(|| serde_json::json!({}));
                self.handlebars
                    .render_template(s, &ctx)
                    .map_err(|e| I18nError::TemplateError(e.to_string()))
            }
            _ => Ok(translation.to_string()),
        }
    }
}

// ---------------------------------------------------------------------------
// Optional axum integration
// ---------------------------------------------------------------------------

#[cfg(feature = "axum")]
pub use axum_integration::AcceptLanguage;

#[cfg(feature = "axum")]
mod axum_integration;

#[cfg(test)]
mod tests {
    use super::*;

    fn create_test_i18n() -> I18n {
        let en_catalog = TranslationCatalog::new("en")
            .add("welcome", Value::String("Welcome, {{name}}!".to_string()))
            .add("goodbye", Value::String("Goodbye!".to_string()))
            .add(
                "items",
                serde_json::json!({
                    "one": "1 item",
                    "other": "{{count}} items"
                }),
            )
            .add(
                "messages",
                serde_json::json!({
                    "hello": "Hello, World!",
                    "nested": {
                        "deep": "Deep value"
                    }
                }),
            );

        let de_catalog = TranslationCatalog::new("de")
            .add(
                "welcome",
                Value::String("Willkommen, {{name}}!".to_string()),
            )
            .add("goodbye", Value::String("Auf Wiedersehen!".to_string()));

        I18n::new("en")
            .fallback("en")
            .add_catalog(en_catalog)
            .add_catalog(de_catalog)
    }

    #[test]
    fn test_simple_translation() {
        let i18n = create_test_i18n();
        let result = i18n.t("goodbye", None).unwrap();
        assert_eq!(result, "Goodbye!");
    }

    #[test]
    fn test_translation_with_interpolation() {
        let i18n = create_test_i18n();
        let result = i18n
            .t("welcome", Some(serde_json::json!({ "name": "John" })))
            .unwrap();
        assert_eq!(result, "Welcome, John!");
    }

    #[test]
    fn test_nested_translation_key() {
        let i18n = create_test_i18n();
        let result = i18n.t("messages.hello", None).unwrap();
        assert_eq!(result, "Hello, World!");
    }

    #[test]
    fn test_deeply_nested_translation() {
        let i18n = create_test_i18n();
        let result = i18n.t("messages.nested.deep", None).unwrap();
        assert_eq!(result, "Deep value");
    }

    #[test]
    fn test_locale_switching() {
        let mut i18n = create_test_i18n();

        let en_result = i18n.t("goodbye", None).unwrap();
        assert_eq!(en_result, "Goodbye!");

        i18n.set_locale("de");
        let de_result = i18n.t("goodbye", None).unwrap();
        assert_eq!(de_result, "Auf Wiedersehen!");
    }

    #[test]
    fn test_fallback_locale() {
        let mut i18n = create_test_i18n();
        i18n.set_locale("de");

        // "messages.hello" only exists in English catalog
        let result = i18n.t("messages.hello", None).unwrap();
        assert_eq!(result, "Hello, World!");
    }

    #[test]
    fn test_translation_not_found() {
        let i18n = create_test_i18n();
        let result = i18n.t("nonexistent.key", None);
        assert!(result.is_err());
    }

    #[test]
    fn test_plural_one() {
        let i18n = create_test_i18n();
        let result = i18n.t_plural("items", 1).unwrap();
        assert_eq!(result, "1 item");
    }

    #[test]
    fn test_plural_other() {
        let i18n = create_test_i18n();
        let result = i18n.t_plural("items", 5).unwrap();
        assert_eq!(result, "5 items");
    }

    #[test]
    fn test_plural_zero() {
        let i18n = create_test_i18n();
        let result = i18n.t_plural("items", 0).unwrap();
        assert_eq!(result, "0 items");
    }

    #[test]
    fn test_number_formatting_en() {
        let i18n = I18n::new("en");
        assert_eq!(i18n.format_number(1234.56), "1234.56");
    }

    #[test]
    fn test_number_formatting_de() {
        let i18n = I18n::new("de");
        assert_eq!(i18n.format_number(1234.56), "1234,56");
    }

    #[test]
    fn test_currency_formatting_usd() {
        let i18n = I18n::new("en");
        assert_eq!(i18n.format_currency(1234.56, "USD"), "$1234.56");
    }

    #[test]
    fn test_currency_formatting_eur() {
        let i18n = I18n::new("de");
        assert_eq!(i18n.format_currency(1234.56, "EUR"), "1234,56 €");
    }

    #[test]
    fn test_plural_rules_english() {
        assert_eq!(PluralRule::for_english(0), PluralRule::Zero);
        assert_eq!(PluralRule::for_english(1), PluralRule::One);
        assert_eq!(PluralRule::for_english(2), PluralRule::Other);
        assert_eq!(PluralRule::for_english(100), PluralRule::Other);
    }

    #[test]
    fn test_plural_rules_german() {
        assert_eq!(PluralRule::for_german(1), PluralRule::One);
        assert_eq!(PluralRule::for_german(0), PluralRule::Other);
        assert_eq!(PluralRule::for_german(2), PluralRule::Other);
    }

    #[test]
    fn test_plural_rules_french() {
        assert_eq!(PluralRule::for_french(0), PluralRule::One);
        assert_eq!(PluralRule::for_french(1), PluralRule::One);
        assert_eq!(PluralRule::for_french(2), PluralRule::Other);
    }

    #[test]
    fn test_catalog_from_json() {
        let json = r#"{"greeting": "Hello", "farewell": "Goodbye"}"#;
        let catalog = TranslationCatalog::new("en").load_json(json).unwrap();

        assert_eq!(catalog.get("greeting").unwrap(), "Hello");
        assert_eq!(catalog.get("farewell").unwrap(), "Goodbye");
    }

    // --- New regression tests for the four fixes ---

    /// Fix 1: I18n must implement Clone so Arc<I18n> patterns work.
    #[test]
    fn test_i18n_clone() {
        let i18n = create_test_i18n();
        let cloned = i18n.clone();
        assert_eq!(cloned.locale(), "en");
        assert_eq!(cloned.t("goodbye", None).unwrap(), "Goodbye!");
    }

    /// Fix 1b: for_locale() returns a cheap clone with the desired locale.
    #[test]
    fn test_for_locale() {
        let i18n = create_test_i18n();
        let de = i18n.for_locale("de");
        assert_eq!(de.locale(), "de");
        assert_eq!(de.t("goodbye", None).unwrap(), "Auf Wiedersehen!");
        // Original is unchanged.
        assert_eq!(i18n.locale(), "en");
    }

    /// Fix 2: t(key, None) with a placeholder must NOT leak {{…}} into output.
    #[test]
    fn test_no_template_leak_with_none_data() {
        let i18n = create_test_i18n();
        // "welcome" = "Welcome, {{name}}!" — data is None
        let result = i18n.t("welcome", None).unwrap();
        assert!(
            !result.contains("{{"),
            "raw Handlebars syntax leaked into output: {result}"
        );
        // Handlebars renders the missing variable as an empty string.
        assert_eq!(result, "Welcome, !");
    }

    /// Fix 3: Slavic plural rules.
    #[test]
    fn test_plural_rules_slavic() {
        assert_eq!(PluralRule::for_slavic(1), PluralRule::One);
        assert_eq!(PluralRule::for_slavic(11), PluralRule::Many); // n%10==1 but n%100==11
        assert_eq!(PluralRule::for_slavic(21), PluralRule::One);
        assert_eq!(PluralRule::for_slavic(2), PluralRule::Few);
        assert_eq!(PluralRule::for_slavic(12), PluralRule::Many); // n%10==2 but n%100==12
        assert_eq!(PluralRule::for_slavic(22), PluralRule::Few);
        assert_eq!(PluralRule::for_slavic(5), PluralRule::Many);
        assert_eq!(PluralRule::for_slavic(0), PluralRule::Many);
    }

    /// Fix 3: Arabic plural rules.
    #[test]
    fn test_plural_rules_arabic() {
        assert_eq!(PluralRule::for_arabic(0), PluralRule::Zero);
        assert_eq!(PluralRule::for_arabic(1), PluralRule::One);
        assert_eq!(PluralRule::for_arabic(2), PluralRule::Two);
        assert_eq!(PluralRule::for_arabic(5), PluralRule::Few); // 5 % 100 = 5 ∈ 3..10
        assert_eq!(PluralRule::for_arabic(11), PluralRule::Many); // 11 % 100 = 11 ∈ 11..99
        assert_eq!(PluralRule::for_arabic(100), PluralRule::Other);
    }

    /// Fix 3: get_plural_rule on a Russian locale (I18n-level wiring).
    #[test]
    fn test_i18n_slavic_plural_rule_wiring() {
        let mut i18n = create_test_i18n();
        i18n = i18n.add_catalog(TranslationCatalog::new("ru").add(
            "items",
            serde_json::json!({ "one": "{{count}} предмет", "other": "{{count}} предметов" }),
        ));
        i18n.set_locale("ru-RU");
        assert_eq!(i18n.t_plural("items", 21).unwrap(), "21 предмет");
    }

    /// Fix 3: unhandled locale falls back without panicking (warns via tracing).
    #[test]
    fn test_unhandled_locale_plural_no_panic() {
        let mut i18n = create_test_i18n();
        i18n.set_locale("xx"); // unknown locale
                               // Should not panic; falls back to English rules.
        let result = i18n.t_plural("items", 5).unwrap();
        assert_eq!(result, "5 items");
    }

    #[test]
    fn plural_fallback_uses_the_language_of_the_catalog_that_owns_each_message() {
        let en = TranslationCatalog::new("en").add(
            "items",
            serde_json::json!({ "one": "{{count}} item", "other": "{{count}} items" }),
        );
        let fr = TranslationCatalog::new("fr").add(
            "items",
            serde_json::json!({ "other": "local generic ({{count}})" }),
        );
        let i18n = I18n::new("fr-CA").add_catalog(en).add_catalog(fr);
        assert_eq!(i18n.t_plural("items", 1).unwrap(), "local generic (1)");
        assert_eq!(
            i18n.for_locale("ru").t_plural("items", 21).unwrap(),
            "21 items"
        );
    }

    #[test]
    fn invalid_local_plural_template_reports_the_rendering_error() {
        let en =
            TranslationCatalog::new("en").add("items", serde_json::json!({ "other": "Items" }));
        let de = TranslationCatalog::new("de")
            .add("items", serde_json::json!({ "one": "{{#if unclosed}}" }));
        let i18n = I18n::new("de").add_catalog(en).add_catalog(de);
        assert!(matches!(
            i18n.t_plural("items", 1),
            Err(I18nError::TemplateError(_))
        ));
    }

    #[test]
    fn laravel_placeholders_are_single_pass_and_keep_missing_values() {
        let catalog = TranslationCatalog::new("en").add(
            "placeholder",
            serde_json::json!(":Name, :NAME, :name, :nickname, :missing"),
        );
        let i18n = I18n::new("en").add_catalog(catalog);
        assert_eq!(
            i18n.trans(
                "placeholder",
                Some(serde_json::json!({"name": "élodie", "nickname": ":NAME"}))
            ),
            "Élodie, ÉLODIE, élodie, :NAME, :missing",
        );
        assert_eq!(i18n.trans("Missing, :name!", None), "Missing, :name!");
    }

    #[test]
    fn laravel_choice_resolves_explicit_intervals_before_unqualified_forms() {
        let catalog = TranslationCatalog::new("en").add(
            "pick",
            serde_json::json!("{0} Empty|[2,4] Group of :count|[5,*] Large group|One|Other"),
        );
        let i18n = I18n::new("en").add_catalog(catalog);
        assert_eq!(i18n.trans_choice("pick", 0, None), "Empty");
        assert_eq!(i18n.trans_choice("pick", 1, None), "One");
        assert_eq!(
            i18n.trans_choice("pick", 4, Some(serde_json::json!({"count": 999}))),
            "Group of 4"
        );
        assert_eq!(i18n.trans_choice("pick", 5, None), "Large group");
    }

    #[test]
    fn literal_json_keys_and_normalized_catalogs_take_part_in_fallback() {
        let catalog = TranslationCatalog::new("pt_BR")
            .load_json(r#"{"Stay.":"Fique.","messages":{"hello":"Olá!"}}"#)
            .unwrap();
        let i18n = I18n::new("PT-br").add_catalog(catalog);
        assert_eq!(i18n.t("Stay.", None).unwrap(), "Fique.");
        assert_eq!(i18n.t("messages.hello", None).unwrap(), "Olá!");
    }

    /// Fix 4: parse_accept_language helper (requires the `axum` feature).
    #[cfg(feature = "axum")]
    #[test]
    fn test_parse_accept_language() {
        use super::axum_integration::parse_accept_language;
        assert_eq!(parse_accept_language("de-DE,de;q=0.9,en;q=0.8"), "de");
        assert_eq!(parse_accept_language("fr"), "fr");
        assert_eq!(parse_accept_language("en-US,en;q=0.9,de;q=0.8"), "en");
        // Highest q wins even if listed second.
        assert_eq!(parse_accept_language("de;q=0.8,fr;q=0.9"), "fr");
        // Empty header → default.
        assert_eq!(parse_accept_language(""), "en");
    }
}
