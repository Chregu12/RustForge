# rf-dusk

Drive Chrome or Firefox through a separately started W3C WebDriver.
Each `Browser` opens its own session. Use a fresh session for each test
and call `quit` when it finishes.

```rust
use rf_dusk::{Browser, BrowserConfig, BrowserType};

let browser = Browser::with_config(
    BrowserConfig::new()
        .browser_type(BrowserType::Firefox)
        .webdriver_url("http://127.0.0.1:4444")
        .base_url("http://127.0.0.1:8000"),
).await?;

browser.visit("/account").await?
    .wait_for_visible("#profile").await?
    .assert_see("Your profile").await?;
browser.attach("input[type=file]", "fixtures/avatar.png").await?;
browser.quit().await?;
```

`with_options` accepts browser-specific WebDriver options, including an
explicit browser binary or private proxy preferences. Use a local driver for
`attach`. The fixture file must be readable on the driver host.

Text assertions use visible document text. Visibility waits poll the actual
element and retry missing and stale elements. Component dropdowns search
inside their menu by exact text or data value. Cookie methods use WebDriver's
browser cookie store. Screenshots compare decoded pixels against a baseline.

WebDriver diagnostics omit driver response payloads and assertion failures
omit observed input values. Treat explicit cookie values, page source,
JavaScript results and screenshots as sensitive test artifacts.

The shared loopback test exercises both engines. Start compatible drivers and
set `RUSTFORGE_WEBDRIVER_URL` for Chrome and `RUSTFORGE_GECKODRIVER_URL` for
Firefox before running the ignored tests.

```sh
cargo test --locked -p rf-dusk --test chrome_http -- --ignored
```

[Laravel Dusk browser tests](https://laravel.com/docs/13.x/dusk)

After navigation or form submission, assert decoded URL parameters with
`assert_query_string_has("project", Some("RustForge"))`. Pass `None` to check
presence, or use `assert_query_string_missing` for absence. For repeated
parameters, a value assertion matches any occurrence.
[Laravel 13 Dusk browser assertions](https://laravel.com/docs/13.x/dusk#available-assertions)

The Rust WebDriver connection uses RustForge TLS for HTTPS and accepts
plaintext HTTP only for direct loopback drivers. WebDriver commands bypass
proxies and redirects fail. These settings apply to the driver connection.
The browser's own TLS and proxy settings remain part of its capabilities.

Use `assert_attribute(selector, name, Some(value))` for an exact DOM
attribute or pass `None` to assert absence. Use `assert_checked` for live
checkbox and radio state after interaction.
