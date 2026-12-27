# rf-i18n

RustForge translations with JSON catalogs, request-local language selection,
fallbacks, and positional or named plural variants.

## Catalogs and translation

```rust
use rf_i18n::{I18n, TranslationCatalog};
use serde_json::json;

fn main() -> rf_i18n::I18nResult<()> {
    let en = TranslationCatalog::new("en").load_json(r#"{
        "messages": { "welcome": "Welcome, {{name}}!" },
        "Welcome.": "Welcome, :Name!",
        "books": "{0} No books|[1,4] You have :count books|[5,*] Many books"
    }"#)?;
    let shared = I18n::new("en").fallback("en").add_catalog(en);

    let local = shared.for_locale("en-GB");
    assert_eq!(
        local.t("messages.welcome", Some(json!({ "name": "Alice" })))?,
        "Welcome, Alice!",
    );
    assert_eq!(
        local.trans("Welcome.", Some(json!({ "name": "alice" }))),
        "Welcome, Alice!",
    );
    assert_eq!(local.trans_choice("books", 3, None), "You have 3 books");
    Ok(())
}
```

An exact JSON key takes precedence over dot-separated traversal. Lookup checks
the active catalog, its parent locales, the configured fallback, and its
parents. Locale tags are compared without ASCII case distinctions. An
underscore in a configured locale is equivalent to a hyphen. Missing entries
in `t` and `t_plural` are errors. These methods continue to use Handlebars
with its default escaping and render absent placeholders as empty strings.

`trans` and `trans_choice` use Laravel-style placeholders. Provide lowercase
ASCII replacement names in a JSON object, and write `:name`, `:Name`, or
`:NAME` in the catalog to select casing. Unknown placeholders remain visible.
Missing translations return the key, with any supplied replacements applied.
These methods produce plain text. Apply the escaping required by your output
context.

`t_plural` reads category maps such as
`{"one":"{{count}} book","other":"{{count}} books"}`.
`trans_choice` accepts these maps with `:count` and also supports
`one|other`, exact integer selectors such as `{0}`, and inclusive intervals
such as `[2,4]` and `[5,*]`. The first matching explicit selector wins. The
numeric argument supplies `:count`. A missing plural category uses the same
catalog's `other` before searching the next catalog. Each fallback catalog
uses its own plural rules.

## Integer plural coverage

The built-in families include English, German, French, Portuguese with a
European Portuguese variant, Spanish, Italian, Russian, Ukrainian, Belarusian,
Bosnian, Croatian, Serbian, Arabic, Polish, Czech, Slovak, Slovenian, and
Hebrew. Chinese, Japanese, Korean, Indonesian, Malay, Thai, and Vietnamese use
the `other` category for integer counts. English-style catalogs can define an
explicit `zero` category. Locales without a rule use the English-style
categories. See [the integer rule table](src/plural.rs) for exact tag mappings.

Named category maps use integer rules for integer inputs. The default `intl`
feature adds CLDR decimal and ordinal forms. The original date and currency
formatting helpers use simplified locale rules.
[Unicode CLDR plural rules](https://www.unicode.org/cldr/charts/latest/supplemental/language_plural_rules.html)

## Axum integration

Enable the `axum` feature and install `Extension(Arc<I18n>)`. The extractor
negotiates against the configured catalogs. Requests with a supported
`?locale=` override use it first. Otherwise the extractor considers all
`Accept-Language` fields in descending quality order, breaking ties by header
order and keeping the first valid occurrence of a repeated tag. It checks exact and parent tags, can use a regional variant for a
matching range, and supports a wildcard. Invalid preferences are skipped.
A named `q=0` exclusion keeps wildcard or less-specific matches from choosing
the excluded catalog. If nothing is acceptable, the application's default,
fallback, or first available catalog is used. Without the extension, the
extractor returns the best primary tag and defaults to English.

```rust
use std::sync::Arc;
use axum::{http::HeaderMap, routing::get, Extension, Router};
use rf_i18n::{AcceptLanguage, I18n};

async fn greet(language: AcceptLanguage, Extension(shared): Extension<Arc<I18n>>) -> (HeaderMap, String) {
    let local = shared.for_locale(&language.0);
    (language.response_headers(), local.trans("Hello!", None))
}

let shared = Arc::new(I18n::new("en"));
let app = Router::new().route("/greet", get(greet)).layer(Extension(shared));
```

Each `for_locale` view owns its locale and shares immutable catalog data. The
response helper provides `Content-Language` and `Vary: Accept-Language`.
See the [local HTTP example](../../examples/i18n-localized-api) for the
complete setup and concurrent loopback tests.
[HTTP Accept-Language](https://www.rfc-editor.org/rfc/rfc9110.html#name-accept-language) · [Language tag lookup](https://www.rfc-editor.org/rfc/rfc4647.html#section-3.4)

The API uses JSON catalogs and Rust values.
[Laravel localization conventions](https://laravel.com/docs/13.x/localization)

## Verification

```sh
cargo test --offline --locked -p rf-i18n --no-default-features
cargo test --offline --locked -p rf-i18n -p i18n-localized-api
```

## Application and package language files

Load language files at startup with `I18n::load_language_files`. The app
directory accepts literal-key catalogs such as `lang/fr.json` and grouped
catalogs such as `lang/fr/messages.json`. Register a `LanguagePackage` with
a namespace and its own language directory to expose
`billing::invoices.status.open`, for example. A matching resource under
`lang/vendor/billing/fr/invoices.json` overrides leaves in the package's
French catalog. Unchanged leaves retain their package values and missing
entries follow the ordinary locale fallback chain. RustForge uses JSON for
grouped files and also accepts directly registered Rust catalogs.

Pipe-separated positional forms follow Laravel 13's locale rules for the
catalog that supplied the translation. This includes languages with three or
more forms. `trans_choice_decimal` also supports exact decimal markers and
inclusive decimal intervals. If no explicit selector matches, the positional
rules choose among unqualified forms. This lets a fully conditional entry
fall back to another catalog when its intervals do not cover the count.

## CLDR decimal and ordinal forms

The default `intl` feature applies ICU4X's CLDR rules to fractional named
categories. Use `trans_number_choice("books", "1.0", NumberChoice::Cardinal,
None)` to preserve the visible decimal places in both rule selection and
`:count` interpolation. This matters in languages with different categories
for `1` and `1.0`. Use `NumberChoice::Ordinal` to select named variants for
positions such as first and second.

`format_localized_decimal("1234.50")` uses the active locale's decimal
separator, grouping and digit system. It accepts exact ASCII decimal text.
Existing integer choice calls keep their configured rule families and explicit
zero behavior. Pipe intervals still use Laravel's positional syntax. Builds
that disable the default features use `other` for fractional named categories.

Compare pipe and interval selection against a disposable Laravel 13 Composer
installation with the PHP CLI.

```sh
RF_LARAVEL_I18N_AUTOLOAD=/path/to/vendor/autoload.php \\
  cargo test --locked -p rf-i18n --test language_files -- --ignored
```

Flat package files such as `fr.json` register literal keys alongside namespaced
grouped files. Application literals override the same package key. A literal
key named `messages` leaves grouped keys such as `messages.welcome` available.

For localized validation responses, enable `rf-validation/localization` and
install the same `Arc<I18n>` extension on the routes. See the
[localization contract and tests](../../docs/LARAVEL_13_LANG.md).
