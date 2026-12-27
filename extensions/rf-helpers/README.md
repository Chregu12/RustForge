# Array, string and number helpers

Enable the `helpers` feature of `rf` or use `rf-helpers` directly. The same
functions are available as `rf::Arr`, `rf::Str` and `rf::Number` in applications.

```rust
use rf_helpers::{Arr, Number, Str};
use serde_json::json;

let mut rows = json!({"books":[{"title":"Café du lac"},{"title":"Zürich"}]});
Arr::data_fill(&mut rows, "books.*.stock", 1)?;
let title = Arr::string(&rows, "books.0.title")?;
assert_eq!(Str::of(title).slug().append(".html").value(), "cafe-du-lac.html");
let ch = Number::for_locale("de_CH")?.with_currency("CHF")?;
assert_eq!(ch.currency_minor(135050, 2)?, "CHF 1’350.50");
# Ok::<(),Box<dyn std::error::Error>>(())
```

- `Arr` shares the [collection data-path engine](../../crates/rf-collections).
  Typed reads distinguish null, missing data and unexpected types. Nested
  query values use bracket notation and RFC 3986 percent encoding.
- `Str` indexes extended grapheme clusters. `Str::of` returns an owned
  `Stringable`. Regular expressions return errors on invalid syntax.
  Markdown is sanitized before returning HTML. English noun inflection is
  separate from the translation catalogue.
- `Number` instances carry locale and currency independently. `currency_minor`
  formats signed integer minor units with an explicit decimal count and an
  ISO code prefix. `currency` and `format` are floating-point presentation
  functions. Parsing verifies grouping when separators are present.
  Word output varies by the language supported by `num2words`, plus German
  integers. Unsupported languages return `NumberError::Spelling`.
- `misc::retry` takes a nonzero attempt count, an async operation, a delay
  function and a retry predicate. `blank` and `filled` treat false and zero
  as present. `throw_if` and `rescue` use Rust `Result`.
- `url::route` looks up the registered name in the current application. It
  now returns `None` for unresolved routes. `path::mix_in` resolves
  versioned files inside an explicit public root. Use the fallible function
  to detect a missing production build.

See the [facade tests](tests/facades.rs) and
[HTTP tests](../../crates/rf/tests/helpers_http.rs).
Run `cargo test --locked -p rf-helpers` and
`cargo test --locked -p rf --features helpers --test helpers_http`.
