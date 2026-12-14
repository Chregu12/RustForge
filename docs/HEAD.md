# Document head

Set metadata in the handler and place `@head` inside your layout. All setters and rendering calls run synchronously. Each request to `rf::app()` or `rf::run(...)` starts with its own page.

```rust
use rf::prelude::*;

fn main() -> std::io::Result<()> {
    get("/about", || async {
        Head::title("About").description("Meet the team.");
        view("about", serde_json::json!({"team": "Rust & Web"}))
    });

    rf::run("127.0.0.1:3000")
}
```

Save this template as `resources/views/about.blade.html`.

```html
<!doctype html>
<html lang="en">
<head>
    <meta charset="utf-8">
    @head
</head>
<body><h1>{{ team }}</h1></body>
</html>
```

The built-in `view(...)` renderer expands the directive in templates, layouts and includes. Ordinary view data such as `{{ team }}` stays escaped. An `@head` inside a data value stays literal.

## Defaults, routes and errors

Apply defaults to the router returned by `rf::app()`. For a listener on an existing Tokio runtime, pass that router to `rf::serve(listener, app)`. Each router owns its defaults.

```rust
use rf::prelude::*;

fn main() {
    let section = Head::route(|h| h.robots("index, follow"));
    Route::get("/news", || async {
        Head::title("Today").when(false, |h| h.hidden_from_robots());
        view("news", serde_json::json!({}))
    })
    .middleware(section)
    .middleware(Head::route(|h| h.description("News and announcements")));

    Route::get("/missing", || async {
        Head::status(404);
        (StatusCode::NOT_FOUND, view("errors.404", serde_json::json!({})))
    });

    let _app = rf::app().layer(Head::defaults(|h| {
        h.title("Daily")
            .suffix(" | Daily")
            .canonical_current("https://news.example.org")
            .og("website")
            .twitter("summary_large_image")
            .error_defaults(|h| h.robots("noindex, follow"))
            .on_error(404, |h| h.exact_title("Page not found"))
    }));
}
```

Resolution applies defaults, route middleware in declaration order, runtime calls, error defaults and the selected status in that order. Later assignments replace the same field. Use a shared `Head::route(...)` middleware on several routes by cloning it. The example renders `Today | Daily` on `/news`. The fallback title stays `Daily` on pages without a title. `exact_title` skips the prefix and suffix.

Call `Head::status(code)` before rendering an error page. It selects metadata for 4xx and 5xx codes. Set the HTTP status on the response separately.

Use `canonical_current` with a trusted HTTP(S) origin. It appends the request path, omits the query string and ignores the incoming Host header. Use `canonical("https://news.example.org/archive")` to specify an exact URL. Explicit URLs preserve their scheme. Links and Open Graph images accept relative paths and HTTP(S) URLs. Unsupported schemes, control characters, backslashes and protocol-relative URLs are skipped. Keep link relations and asset origins under application control.

## Social cards, discovery and JSON-LD

```rust
use rf::{head::{Image, Schema}, prelude::*};

fn main() {
    get("/books", || async {
        Head::title("Books")
            .description("Our latest releases")
            .og("website")
            .meta("og:site_name", "Bookshop")
            .og_image(Image::from("/cover.jpg").alt("Cover").size(1200, 630))
            .twitter("summary_large_image")
            .theme_color("#123456")
            .favicon("/icon.svg")
            .preload("/fonts/body.woff2", "font")
            .alternate("de", "/de/books")
            .feed("/books.rss", "New releases")
            .schema(Schema::breadcrumbs([("Home", "/"), ("Books", "/books")]))
            .schema(Schema::faq([("Do you ship?", "Yes.")]))
            .schema(serde_json::json!({
                "@context": "https://schema.org",
                "@type": "Organization",
                "name": "Bookshop"
            }));
        view("books", serde_json::json!({}))
    });
}
```

Open Graph inherits the document title, description and canonical URL. Twitter inherits the social title, description and first image. Override fields with `meta("og:title", ...)`, `meta("twitter:title", ...)` or `twitter_image(...)`. Images added via `og_image` replace default images, keep insertion order and update by URL. A simple string such as `og_image("/cover.jpg")` works too.

Use `meta(key, value)` for custom fields and `link(rel, href)` for additional links. Font preloads include `crossorigin="anonymous"`. The builder's `pwa(name, manifest)` sets app and iOS metadata and links the manifest. Serve the manifest and service worker from your application.

`schema` accepts JSON objects and arrays, skips scalars and emits identical values once. RF escapes script delimiters while preserving the JSON data. Applications supply and validate their schema.org fields.

## Other renderers and tests

- `Head::render()` returns encoded HTML for the contents of `<head>`. Render after setting the page metadata. Multiple reads return the same tags until metadata changes.
- `Head::to_array()` returns a serializable `ResolvedHead` with `title`, `meta`, `links`, `images` and `schemas`. Use `json(Head::to_array())` for structured output. Values in this representation are unescaped.
- For Tera, enable the `views` feature on `rf` (on by default). Call `Head::register_tera()?` after `rf::web::views::ViewEngine::init(...)`. Render `{{ head() | safe }}` in the template. Reserve `safe` for trusted HTML such as this renderer's output.
- For a standalone Axum router, add `.layer(axum::middleware::from_fn(rf::head::capture_head))` after registering the routes. Add the defaults layer last so the middleware can read it.
- Use `Head::scope(async { ... }).await` for isolated tests or work outside HTTP. Nested scopes restore the previous page when they finish or are dropped. Spawned Tokio tasks start without a page. Outside a scope, reads yield empty metadata and setters panic with setup instructions.

RF uses middleware for route metadata, explicit error selection, and direct HTML or structured output. It has no automatic Livewire or Inertia client synchronization.
