# rf-blade

Render Blade-style templates from Rust data. Use a `BladeTemplates` catalog for
precompiled page templates, layouts, includes, and anonymous components.

```rust
use rf_blade::BladeTemplates;
use serde_json::json;

let mut templates = BladeTemplates::new();
templates.insert("components.notice", "<article {{ $attributes }}>{{ $slot }}</article>")?;
templates.insert("home", r#"
    <x-dynamic-component :component="$component" class="notice">
        <p>{{ $message }}</p>
    </x-dynamic-component>
"#)?;

let html = templates.render("home", json!({
    "component": "notice",
    "message": "<welcome>",
}))?;
assert!(html.contains("<p>&lt;welcome&gt;</p>"));
# Ok::<(), rf_blade::BladeError>(())
```

Register component templates under `components.<name>`. In a tag, a bound
attribute such as `:title="$article.title"` resolves against caller data,
while a plain attribute remains literal. An anonymous component receives its
resolved props, `$attributes`, `$slot`, and named slots as variables.
Pass a named slot using `<x-slot:heading>…</x-slot:heading>`. The component
can display it with `{{ $heading }}`. Rendering escapes variable and
attribute values, and rendered slot markup can be inserted into the
component's HTML. Use application-owned templates and raw interpolations only
for trusted HTML fragments. Pass the issued token as the `csrf_token`
template value when using `@csrf` with a server-side CSRF check.

The catalog resolves includes, parent layouts, and dynamic component lookups
from precompiled names. An unknown template or component is an error.
`RenderContext::with_components` also resolves registered Rust components.
The optional Blade feature in `rf-view` prepares a catalog from a Folio page
root at startup. [Laravel Blade dynamic components](https://laravel.com/docs/13.x/blade#dynamic-components) ·
[Folio Blade pages](../../crates/rf-view/README.md#blade-pages-and-components)

Licensed under MIT OR Apache-2.0.

### Validation errors

Pass an `errors` object to the renderer. Its keys are field names, including
dotted names, and its values are arrays of validation messages. For named
bags, pass the same data structure under `error_bags.<bag>`.

```blade
<input name="email" class="@error('email', 'registration') is-invalid @enderror">
@error('email', 'registration')
  <p role="alert">{{ $message }}</p>
@else
  <p>Use the address where you want to receive your confirmation link.</p>
@enderror
```

The block makes the first error available as `$message`. Ordinary Blade
interpolation escapes it. Nested blocks restore the surrounding message.
See [Laravel 13 Blade validation errors](https://laravel.com/docs/13.x/blade#validation-errors).

Use `@checked`, `@selected`, `@disabled`, `@readonly`, and `@required` with
the same expressions as `@if`. A true expression renders the corresponding
HTML boolean attribute. For example, `<input @required($needs_email)>`
makes the field required when `needs_email` is true.
[Laravel 13 Blade form attributes](https://laravel.com/docs/13.x/blade#additional-attributes)

Control conditions support parenthesized expressions, `!`, `&&`, `||`,
equality and inequality, and numeric ordering. These evaluate RustForge
template data. They do not execute PHP or invoke arbitrary functions.

Conditional blocks also support `@unless`, `@isset`, and `@empty` with
matching end directives. Pass one JSON-backed expression to each directive.
Use `@forelse($items as $item)` with an `@empty` branch and `@endforelse`
to show fallback content for an empty collection.
