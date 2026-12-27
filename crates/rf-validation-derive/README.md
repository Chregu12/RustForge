# rf-validation-derive

The `rf` facade exports both the `Validate` trait and the RustForge derive. A
project using only `rf-validation` can enable its `derive` feature, import
`rf_validation::{Validate, ValidateDerive}` and use `#[derive(ValidateDerive)]`.
The regular `rf_validation::Validate` derive uses the external validator
crate's attribute syntax.

```rust
use rf::Validate;

#[derive(Validate)]
struct Item {
    #[validate(required, message = "Choose a product")]
    #[validate(between = [2, 64])]
    name: String,
    #[validate(integer, min = 1)]
    units: i32,
}

#[derive(Validate)]
struct Order {
    deliver: bool,
    #[validate(required_if = ["deliver", "true"], email)]
    contact: Option<String>,
    #[validate(required, nested)]
    items: Vec<Item>,
}

let order = Order {
    deliver: true,
    contact: None,
    items: vec![Item { name: "Brot".into(), units: 1 }],
};
let errors = order.validate().unwrap_err();
assert_eq!(errors.field_errors()["contact"][0].code, "required_if");
```

## Rule behavior

- `required` rejects absent options, blank strings and empty collections.
  `required_if` and `required_unless` compare a named sibling with a string
  literal. Use `"true"` or `"false"` for booleans. `required_with = "contact"`
  requires this field when the sibling is present and filled. These checks
  run even when the field is `None`. Other rules skip `None`.
- `min`, `max` and `between` take nonnegative integer bounds. They measure
  numeric values on primitive numbers and fields with numeric rules, Unicode
  scalar counts on strings and item counts on collections. Bounds are inclusive.
- `integer`, `numeric`, `positive` and `negative` accept typed numbers or their
  text representation. `digits = 4` and `digits_between = [4, 6]` require ASCII
  digits throughout. Use strings to preserve leading zeroes.
- `email`, `url`, `ip`, `uuid`, `string`, `alpha`, `alpha_numeric`,
  `lowercase`, `uppercase`, `regex`, `starts_with` and `ends_with` validate
  strings. An invalid regex rejects the value.
- `date`, `before`, `after` and `between_dates` use calendar dates in
  `YYYY-MM-DD` form. `before` and `after` are strict. `between_dates` includes
  both endpoints. For a custom format use strftime syntax such as
  `date_format = "%d.%m.%Y"`.
- `#[validate]` and `#[validate(nested)]` validate nested objects and vectors.
  `ValidatedJson` reports HTTP 422 errors using paths such as `items.1.units`.
  A message applies to the rules in its own attribute. Separate attributes
  can have different messages.

## Database checks

The synchronous rules use the configured `rf_orm::DB` connection.
`exists = "users"` and `unique = "users"` use the field name as the column.
Specify `exists = ["users", "id"]` to override it.
`unique = ["users", "email", "id"]` and
`unique_ignore = ["users", "email", "id"]` exclude the record with `self.id`.
Set the excluded ID from the record authorized for editing. Keep a database
unique constraint because concurrent writes can pass validation together.
An unavailable connection or a value that cannot be bound fails validation.

## Tests

```sh
cargo test --locked -p rf-validation-derive
cargo test --locked -p rf-validation --features derive --test derive_http
```

The [relocated starter test](../forge-cli/tests/new_project.rs) also compiles
and runs the facade example in a standalone consumer.
