# rf-inertia

Inertia.js adapter for RustForge - Build modern single-page applications using server-side routing and controllers.

## Overview

Inertia.js allows you to create fully client-side rendered, single-page apps, without much of the complexity that comes with modern SPAs. It does this by leveraging existing server-side patterns that you already love.

The Axum adapter renders an HTML shell for initial visits and an Inertia page
object for subsequent requests. It has a JSON script bootstrap for Inertia 3
and retains the earlier data-attribute bootstrap by default.

## Features

- **Page responses** - Match server component names to browser components
- **Shared data** - Share data across all pages (e.g., authenticated user, flash messages)
- **Lazy props** - Defer heavy computations until they're actually needed
- **Partial reloads** - Only reload the data you need
- **Asset versioning** - Automatic cache busting
- **Axum integration** - First-class support for Axum web framework

## Installation

Add to your `Cargo.toml`:

```toml
[dependencies]
rf-inertia = "0.1"
axum = "0.8"
```

## Quick Start

### 1. Setup Middleware

```rust
use axum::{Router, routing::get};
use rf_inertia::{InertiaConfig, InertiaMiddleware};

#[tokio::main]
async fn main() {
    let config = InertiaConfig::new()
        .root_view("app")
        .version("v1.0.0");

    let app = Router::new()
        .route("/", get(index))
        .route("/dashboard", get(dashboard))
        .layer(InertiaMiddleware::layer(config));

    // Start server...
}
```

### 2. Create a Handler

```rust
use rf_inertia::Inertia;
use serde::Serialize;

#[derive(Serialize)]
struct User {
    name: String,
    email: String,
}

async fn index() -> Inertia {
    let user = User {
        name: "John Doe".to_string(),
        email: "john@example.com".to_string(),
    };

    Inertia::render("Dashboard/Index")
        .with("user", user)
        .with("title", "Welcome!")
}
```

### 3. Create Your Frontend Component

**Vue 3 Example:**

```vue
<template>
  <div>
    <h1>{{ title }}</h1>
    <p>Welcome, {{ user.name }}!</p>
  </div>
</template>

<script setup>
defineProps({
  user: Object,
  title: String,
})
</script>
```

**React Example:**

```jsx
export default function Index({ user, title }) {
  return (
    <div>
      <h1>{title}</h1>
      <p>Welcome, {user.name}!</p>
    </div>
  );
}
```

## Inertia 3 and Vite

Enable Inertia 3's JSON script bootstrap and pass trusted, manifest-generated
tags to the HTML shell.

```rust
let assets = rf_vite::ProductionAssets::load("public/build", "resources/js/app.js").await?;
let config = rf_inertia::InertiaConfig::new().version(assets.version());
let (tags, asset_routes) = assets.into_parts();
let layer = rf_inertia::InertiaMiddlewareLayer::new(config)
    .with_json_bootstrap()
    .with_head_html(tags);
let app = pages.layer(layer).merge(asset_routes);
```

Use page names that the client resolves through `createInertiaApp`. Asset
version negotiation and partial reloads run on the same router. Generated
React, Vue, and Svelte apps exercise the protocol in Chrome.
[Inertia protocol](https://inertiajs.com/docs/v3/core-concepts/the-protocol) ·
[Breeze browser starters](../rf-breeze/README.md#react-vue-and-svelte-starters)

## Advanced Usage

### Shared Props

Share data across all Inertia pages.  Shared props require the middleware — add them
**before** passing the layer to the router:

```rust
use rf_inertia::{InertiaConfig, InertiaMiddlewareLayer};

let config = InertiaConfig::new();
let layer = InertiaMiddlewareLayer::new(config);

// Populate shared props before starting the server
layer.shared_props().add("app_name", "RustForge").await;
// Put authenticated user data in the current handler's page props.

let app = Router::new()
    .route("/", get(index))
    .layer(layer);  // shared props are merged into every Inertia response
```

> **Note:** Handlers that return `Inertia` **require** `InertiaMiddlewareLayer` on the
> router to work correctly.  Without the middleware, browser requests receive raw JSON
> instead of an HTML page, and shared props are not merged.

### Lazy Props

Defer expensive computations:

```rust
async fn dashboard() -> Inertia {
    Inertia::render("Dashboard/Index")
        .with("user", get_user())
        .with_lazy("stats", || {
            // This will only be evaluated when explicitly requested
            compute_expensive_stats()
        })
}
```

### Partial Reloads

Only reload specific props on client-side navigation:

```typescript
// Frontend (Vue/React)
router.reload({
  only: ['stats'], // Only reload the 'stats' prop
});
```

### Asset Versioning

Various versioning strategies:

```rust
use rf_inertia::{InertiaConfig, AssetVersion};

// Fixed version
let config = InertiaConfig::new().version("v1.0.0");

// From environment variable
let config = InertiaConfig::new()
    .version_fn(|| std::env::var("APP_VERSION").unwrap_or("1".to_string()));

// From Git commit
let config = InertiaConfig::new()
    .version_fn(|| AssetVersion::from_git_hash().get());

// From file timestamp
let config = InertiaConfig::new()
    .version_fn(|| AssetVersion::from_file("public/mix-manifest.json").get());
```

### Conditional Props

```rust
async fn show_user(user_id: i64, is_admin: bool) -> Inertia {
    let user = get_user(user_id);

    Inertia::render("Users/Show")
        .with("user", user)
        .when(is_admin, "secret_data", get_secret_data())
        .when_some("optional", get_optional_value())
}
```

## Laravel Parity

This implementation aims for 100% feature parity with Laravel's Inertia adapter:

| Feature | Status | Notes |
|---------|--------|-------|
| Basic rendering | ✅ | Full support |
| Props | ✅ | Full support |
| Shared data | ✅ | Full support |
| Lazy props | ✅ | Full support |
| Partial reloads | ✅ | Full support |
| Asset versioning | ✅ | Multiple strategies |
| Validation errors | ✅ | Via flash messages |
| Server-side rendering | 🚧 | Planned |

## Examples

Use the [renderer](src/render.rs) and [response type](src/response.rs) to
connect a client application. This extension ships server-side code only.

## License

MIT

The SSR transport uses RustForge TLS for remote `https://` renderers and
accepts direct `http://` only for loopback hosts. It bypasses proxies and
refuses redirects and URLs containing credentials.
