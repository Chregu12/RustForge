# rf-view

rf view for RustForge

## Overview

This crate is part of the RustForge framework, providing essential functionality for building modern web applications in Rust.

## Features

- Type-safe and performant
- Async/await support with Tokio
- Seamless integration with other RustForge components
- Production-ready implementations

## Installation

Add this to your `Cargo.toml`:

```toml
[dependencies]
rf-view = { path = "../rf-view" }
```

## File-based pages and metadata

Use `rf_view::{Folio, Head}` directly or import the same types from
`rf::web::views`.

| File relative to the page root | URL |
| --- | --- |
| `index.tera` | `/` |
| `guide/index.html` | `/guide` |
| `guide/setup.tera` | `/guide/setup` |
| `posts/[slug].tera` | `/posts/{slug}` |
| `files/[...path].tera` | `/files/{*path}` |
| `_layouts/base.tera` | Tera layout |

```rust
use axum::Router;
use rf_view::{Folio, Head};

fn pages() -> Result<Router, Box<dyn std::error::Error>> {
    let mut site = Folio::load("templates/pages")?
        .with_defaults(Head::new().description("Example site"));

    site.set_page_head(
        "posts/[slug].tera",
        Head::new().robots("index, follow"),
    )?;
    site.set_page_handler("posts/[slug].tera", |request, mut page| async move {
        if let Some(slug) = request.params.get("slug") {
            page.head = page.head.title(slug);
        }
        Ok(page)
    })?;

    Ok(Router::new().nest("/site", site.into_router()))
}
```

In `_layouts/base.tera` inside the page root, insert the generated fragment in
the document head.

```html
<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  {{ head_html | safe }}
</head>
<body>{% block content %}{% endblock content %}</body>
</html>
```

A page can extend that layout and render the URL parameters.

```html
{% extends "_layouts/base.tera" %}
{% block content %}
  <h1>{{ params.slug }}</h1>
{% endblock content %}
```

The router inserts `params` and `head_html` after the page handler returns.
Keep autoescaping enabled for page data, and use `safe` only for the generated
head fragment. Layouts and pages are trusted Tera source files. They are read
at startup, and URL paths are resolved against the registered routes. Rebuild
the router to pick up filesystem changes. Template names use forward slashes on
all platforms. Hidden entries are skipped, and symlinks and Windows reparse
points inside the page root are rejected.

Static routes take precedence over parameters. Catch-all parameters are
nonempty and appear at the end of a route. Named and catch-all parameters
cannot share the same route branch. Duplicate routes fail at startup, including
an index and a named page producing the same URL. The page router serves GET
and HEAD. Use Axum's router APIs for other HTTP methods, host routing, and
surrounding error responses. A page handler can supply extra context, fetch
application data, or return its own response.

Name pages and keep the route generator before mounting the router. Pass the
same static mount prefix to the generator when nesting the router. Path
parameters are UTF-8 encoded. Catch-alls accept slash-separated segments.

```rust
site.name_page("posts/[slug].tera", "posts.show")?;
let routes = site.named_routes().with_mount("/site")?;
let post = routes.path("posts.show", &[("slug", "café")])?;
assert_eq!(post, "/site/posts/caf%C3%A9");
```

Use `site.layer_pages` to attach asynchronous Axum middleware to a template
or directory. Its filter receives normalized template names. The first
registered layer runs first and can set request extensions or reject the
request before a model lookup runs.

```rust
site.layer_pages(|template| template.starts_with("account/"), require_login);
```

### Metadata precedence

The order is site defaults, per-page metadata, and request-time metadata.
Higher layers replace matching fields or keys. Removal methods suppress values
from lower layers. Titles and attributes are escaped, canonical and Open Graph
resource URLs require absolute HTTP or HTTPS URLs, and JSON-LD is escaped for
its script context. The key passed to `Head::json_ld` determines replacement,
and the entire document for that key is replaced. Use `breadcrumbs` for an
ordered schema.org breadcrumb list.

Use `HeadLink` for resource hints, icons, manifests, pagination, feed discovery
or alternate-language URLs. Give each link a stable key so a higher layer can
replace it. Use `theme_color` with an optional media query and `twitter` for
explicit card fields. Call `twitter_from_open_graph(true)` in the site defaults to
fill missing card fields from the final page's Open Graph metadata.

```rust
use rf_view::{Head, HeadLink};

let head = Head::new()
    .theme_color("#173459", Some("(prefers-color-scheme: dark)"))
    .twitter_from_open_graph(true)
    .link("app-manifest", HeadLink::new("manifest", "/site.webmanifest")?)?
    .link(
        "brand-font",
        HeadLink::new("preload", "/assets/brand.woff2")?
            .attribute("as", "font")?
            .attribute("crossorigin", "anonymous")?,
    )?;
```

### Blade pages and components

Enable the `blade` feature on `rf-view` to discover `.blade.php` and
`.blade.html` pages alongside Tera. Both Blade extensions contain RustForge
Blade template syntax. The full suffix is removed when determining the route.
Blade files under `components/`, `_components/`, `layouts/` and underscored
paths are available to templates without becoming routes. Templates reference
files through dot-separated names, such as `layouts.app`.

In a Blade layout, render the generated Head fragment in HTML context.

```html
<head>{!! $head_html !!}</head>
<main>@yield('content')</main>
```

In a Blade page under `posts/[slug].blade.php`, the page handler can insert
a component name such as `cards.compact` and set per-request metadata.

```html
@extends('layouts.app')
@section('content')
<x-dynamic-component :component="$card">
  <x-slot:heading>{{ $params.slug }}</x-slot:heading>
  <p>{{ $summary }}</p>
</x-dynamic-component>
@endsection
```

The component is selected from precompiled templates under the same page
root. The renderer resolves only registered names and includes Blade slots,
bound variables, and HTML-escaped attributes. Page handlers are asynchronous
Rust render hooks. Bind a filename parameter to a typed application lookup:

```rust
folio.bind_model("posts/[post].blade.php", "post", |id: u64, extensions| async move {
    // Apply tenant or authorization constraints using the application context.
    lookup_post(id, extensions).await
})?;
```

The lookup returns `Result<Option<T>, axum::response::Response>`. A missing
model or malformed key returns 404 before the page render hook. Successful
models are serialized into the template context. The path parameters remain
available under `params`. Use `bind_models("Post", resolver)` to register the
lookup once for every page containing a `[Post]` filename segment. [Laravel Folio] · [Laravel Head]

### Reactive server components

Implement `rf_view::reactive::ReactiveComponent` with a Rust model, a
deserializable action enum, and a template renderer. Wrap it in
`Reactive::<YourComponent>::new(session_capacity)`, and mount its action
router and the browser module on your application.

```rust
let component_routes = component.clone().router("/components/counter");
let client = rf_view::reactive::client_router("/assets/reactive.mjs");
let app = app.merge(secured(component_routes)).merge(client);
```

Authenticate both initial pages and component endpoints. Your middleware
provides `ReactiveSession` from the authenticated session, and checks CSRF on
POST. A Folio handler calls `component.mount("/components/counter", &session)`
and places the returned trusted fragment into the template. Render that
fragment as HTML, and load the client with
`<script type="module" src="/assets/reactive.mjs"></script>`.

Component markup declares `<form data-rf-action="increment">` and supplies
a CSRF token in a hidden input named `_token`. The client sends one typed
action with the current revision, and replaces the component contents with
the server's HTML. An action enum can use
`#[serde(tag = "type", content = "fields", rename_all = "snake_case")]`.
On a stale revision the browser refreshes the component and emits
`rf:conflict`. For an HTTP 403, the browser refreshes the markup through the
authenticated GET endpoint so a rotated CSRF token can reach the form.
The denied action emits `rf:error` and is never replayed. Failed validations
also emit `rf:error`. Implementations should restrict actions to modifications of their candidate model and keep
rendering deterministic. Competing actions can both prepare candidate states.
Only the winning revision commits, so external effects require their own
transactional consistency.

Use `Reactive::new` for state restricted to one process. For multiple replicas
or restarts, enable `reactive-postgres` and construct the store with
`Reactive::<YourComponent>::with_postgres(pool, "profile-counter").await`.
For processes sharing one host and a persistent SQLite file, use
`reactive-sqlite` and `with_sqlite` instead. Use the same database and component
namespace across replicas. Choose distinct namespaces for different components
and applications. SQL-backed models implement Serde serialization and
deserialization, with a 64 KiB limit on the serialized model. The database
role needs table creation permission on initial setup.

Derive the component session key from a trusted server-issued session identity.
When login or a session renewal changes that identity, call
`component.renew(&old, &new).await` for each safe-to-preserve component,
and invalidate the old authentication credential. A successful move advances
the revision. A destination that already owns state receives a conflict.
On logout or expiry call `component.try_forget(&session).await` after
revoking the credential. Use a fresh identity before mounting a component
after a user or privilege change, and only preserve state appropriate for the
new identity. The application coordinates its login, CSRF token, and session
commit with component state operations.

The Chrome test demonstrates actions without a document navigation,
session isolation, stale-action rejection, and validation leaving state
unchanged. The SQLite browser test uses two Rust processes, competes over one
revision, rotates a persistent `rf-web` session and its CSRF token, and checks
the persisted state after process restart. Set `RF_REACTIVE_CHROMEDRIVER` to
the local executable for Chrome, or set `RF_REACTIVE_PLAYWRIGHT` to the path of a
local Playwright package with its matching WebKit build installed. Set
`RF_REACTIVE_PLAYWRIGHT_BROWSER=chrome` to use the installed Chrome channel.
The runners use an isolated browser context and the local application origin.

```sh
cargo test --locked -p rf-view --test reactive_browser server_actions -- --ignored
cargo test --locked -p rf-view --features reactive-sqlite --test reactive_browser \
  shared_sqlite_coordinates -- --ignored
RF_VIEW_TEST_POSTGRES_URL=postgres://localhost/rf_view_test \
  cargo test --locked -p rf-view --features reactive-postgres --lib \
  postgres_checks_conflicts -- --ignored
```

The PostgreSQL contract test creates and removes its own schema. Run it against
a disposable local database using an account allowed to create schemas.

[Laravel Folio]: https://laravel.com/docs/13.x/folio
[Laravel Head]: https://laravel.com/docs/13.x/head

## Tera compatibility

The RustForge view engines use Tera 1.20 with its original HTML autoescaping
and URL filters. For a standalone engine, use `rf_view::template_engine()` or
call `rf_view::register_template_builtins(&mut tera)` on your own instance.
These functions install the standard `date`, `now`, `slugify`,
`filesizeformat`, and `get_random` helpers. The `date` filter uses bundled
Jiff timezone data for IANA names and keeps Chrono time-format specifiers.

[Tera 2.4 changes its template and callback contracts][Tera migration].
For example, a Tera 1 template using `items.0` or `slice` fails on Tera 2.4,
and `urlencode` handles literal percent signs differently with tera-contrib.
Keeping the Tera 1 parser and replacing its timezone dependency preserves
these templates and removes the `chrono-tz` and `chrono-tz-build` dependencies.

[Tera migration]: https://github.com/Keats/tera/blob/master/MIGRATION.md

## Documentation

For detailed documentation, run:

```bash
cargo doc --package rf-view --open
```

## License

This project is licensed under the MIT OR Apache-2.0 license.

## Contributing

Contributions are welcome! Please see the main RustForge repository for guidelines.

## Part of RustForge

This crate is part of [RustForge](https://github.com/RustForge/RustForge), a comprehensive full-stack application framework for Rust.

### Keyed children and action validation

Mount an independent child with `Reactive::mount_keyed(endpoint, session, key)`.
When a parent action returns a child wrapper with the same endpoint and key,
the browser retains that child's DOM and revision. Use a distinct endpoint
or a separately scoped server component for each independent state. Keep
keys unique per parent. Children removed by the next parent render are removed
from the page.

Implement `ReactiveComponent::act_validated` to return
`ReactiveError::Invalid(BTreeMap<String, Vec<String>>)`. The browser emits
`rf:invalid` with `event.detail.errors` on HTTP 422. The rejected candidate
leaves the model and revision intact. Render error text with `textContent`.
[Livewire nesting](https://livewire.laravel.com/docs/4.x/nesting) ·
[Livewire validation](https://livewire.laravel.com/docs/4.x/validation)

For shareable public filters, set `ReactiveComponent::QUERY_FIELDS` to the
allowed query names and implement `render_query(&Model, &BTreeMap<String, String>)`.
For example, allow `status`, map its value to a closed set of filter options,
and render the resulting list. Missing values can select the component's
default view. Give each component on a page distinct query names.

The browser automatically fetches the projected view on page load and Back or
Forward. The endpoint authenticates the session and renders a read-only
projection. It does not call an action or change stored state or revisions.
The framework allows up to 16 declared names, limits each decoded value to
256 bytes and the raw query to 4096 bytes, rejects duplicate allowed
parameters, and drops unknown names. Application
code validates the meaning of allowed values.

To update the URL after a successful action, mark a form with
`data-rf-history="push"` or `"replace"` and a rendered control with
`data-rf-query="status"`. Empty values remove the parameter. Opted-in
components write declared fields only. Back or Forward also emits
`rf:history` on `document` with `detail.search`.
[Livewire URL query parameters](https://livewire.laravel.com/docs/4.x/url)
