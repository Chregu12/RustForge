# Laravel 13 localization contracts

| Laravel contract | RustForge API | Local evidence | Boundary |
| --- | --- | --- | --- |
| [Locale selection](https://laravel.com/docs/13.x/localization#configuring-the-locale) | `I18n::for_locale` creates an immutable request view. Axum's `AcceptLanguage` negotiates a configured catalog using query override, weighted headers and parent tags. | [Concurrent localized HTTP](../examples/i18n-localized-api/src/main.rs), [validator HTTP](../crates/rf-validation/tests/precognition_http.rs) | Applications configure supported catalogs. Request handlers can choose when to emit `Content-Language` and `Vary` using `response_headers`. |
| [Language files and JSON keys](https://laravel.com/docs/13.x/localization#defining-translation-strings) | `I18n::load_language_files` loads grouped JSON, exact literal JSON, package namespaces and recursive application overrides. Flat package literals share the application literal keyspace, with app files winning. Exact literal keys leave grouped descendants available. | [Catalog fixture paths and assertions](../crates/rf-i18n/tests/language_files.rs) | Convert grouped PHP arrays to JSON. RustForge does not execute PHP. |
| [Lookup, replacements and fallback](https://laravel.com/docs/13.x/localization#retrieving-translation-strings) | `trans`, `has`, `has_for_locale`, `translation_text` and `replace_placeholders`. Request catalogs and their parents are checked before configured fallback catalogs. | [Lookup and substitution tests](../crates/rf-i18n/src/lib.rs), [language files](../crates/rf-i18n/tests/language_files.rs) | Laravel-style helpers produce plain text. Escape for the output context. |
| [Pluralization](https://laravel.com/docs/13.x/localization#pluralization) | `trans_choice` and `trans_choice_decimal` accept pipe forms and explicit intervals. `trans_number_choice` additionally supports CLDR categories and ordinals with `intl`. Each fallback catalog supplies its own rules. | [Language files](../crates/rf-i18n/tests/language_files.rs), [integer rules](../crates/rf-i18n/src/plural.rs), [ICU tests](../crates/rf-i18n/src/intl.rs) | See the package's supported rule families. Eloquent model-name inflection remains separate. |
| [Validation messages, names and indexes](https://laravel.com/docs/13.x/validation#customizing-the-error-messages) | Enable `rf-validation/localization`. Install `Extension(Arc<I18n>)` for `Validated<T: FormRequest>` and Precognition scalar rules, or call `Validator::localize` explicitly. Supports field and wildcard messages, friendly attribute names, type-specific size rules and positional placeholders. | [Nested validator unit test](../crates/rf-validation/src/validator.rs), [FormRequest and Precognition on loopback TCP](../crates/rf-validation/tests/precognition_http.rs) | Applications supply catalogs. Custom rule implementations may expose safe replacement parameters through `Rule::message_parameters`. The separate `ValidatedJson<T: validator::Validate>` extractor and custom multipart file callbacks keep their own message contracts. |

The aggregate `rf/localization` feature, also enabled by `rf/full`, exposes
`rf::lang` and reexports `AcceptLanguage`, `I18n`, `TranslationCatalog`, and
`LanguagePackage`. The first three are available from `rf::prelude`. See the
[facade HTTP test](../crates/rf/tests/localization_http.rs).

For migration, export PHP grouped resources as JSON objects, preserve literal
keys and package names, and register the catalog before accepting requests.
Error codes and each HTTP response shape stay stable. An explicit
`FormRequest::messages` override takes precedence over catalog text.
