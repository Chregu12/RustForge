# RF Breeze

Breeze installs an Axum authentication starter backed by
rf-auth-scaffolding. The connected service manages accounts, Argon2 password
hashing, browser sessions, remember cookies, logout, password recovery, email
confirmation, profile updates, password changes, and session revocation.

## Generate and mount the starter

```rust
use rf_breeze::{BreezeScaffold, InstallOptions};

BreezeScaffold::new(".")?.install(&InstallOptions::default()).await?;
```

The installer preserves existing files. Reinstalling identical files succeeds.
When adopting Breeze in an existing application, merge the generated module
declarations with your project by hand if the installer reports a conflict.

The generated **application** needs Axum 0.8, Tokio for serving, and
rf-auth-scaffolding from the same RustForge checkout. For a sibling checkout:

```toml
[dependencies]
axum = "0.8"
tokio = { version = "1", features = ["macros", "rt-multi-thread", "net"] }
rf-auth-scaffolding = { path = "../RustForge/extensions/rf-auth-scaffolding" }
```

For an SQLite starter with `default-features = false`, add
`features = ["sqlite"]` to `rf-auth-scaffolding`.

Expose the generated modules in your crate.

```rust
mod controllers {
    pub mod auth;
    pub mod dashboard;
}
mod middleware;
mod routes {
    pub mod auth;
    // Add pub mod api; when InstallOptions::with_api is true.
}
```

Mount the router at the externally visible site root. Use the public HTTPS
origin for deployment or an HTTP loopback origin for development. Use
`sqlite://private/breeze.sqlite?mode=rwc` in an application-owned directory
or a dedicated PostgreSQL database. The generated connector requires a
notification sink when password recovery or registration verification is enabled.

```rust
use rf_auth_scaffolding::{email::EmailService, AuthConfig};
use std::sync::Arc;

let config = AuthConfig {
    app_url: "https://app.example.com".into(),
    from_email: "accounts@example.com".into(),
    ..Default::default()
};
let mail = Arc::new(EmailService::new(
    config.clone(), smtp_host, smtp_user, smtp_password,
));
let router = routes::auth::connect(config, &database_url, Some(mail)).await?;
```

Supply SMTP settings from application configuration. The default auth service
features include SMTP support. Applications can instead implement
`NotificationSink` with their mail or durable queue adapter. The upstream
router serves the working auth forms and uses `Origin` validation for writes.
The installed Blade views are customization assets.

With `with_api`, call `routes::auth::connect_state` and merge
`routes::auth::auth_routes(state.clone())` with `routes::api::api_auth_routes(state)`.
`GET /api/user` returns the authenticated profile through the same cookie.
The generated `GET /profile` includes forms for profile and password changes
and revocation of other sessions. Confirming a new email address requires its
notification link. Account deletion is available through the authenticated
`DELETE /user` form endpoint for application clients.

For TOTP, use `AuthService::connect_with_two_factor` with the `two-factor`
feature, a dedicated `KeyRing`, and the configured HTTPS origin. Match the
backend's `require_email_verification` setting to your installer options, add
the notification sink, and pass the resulting `Arc<AuthState>` to the route
builders. Share the database and key ring across workers.

## Optional production assets

The dashboard and profile render as standalone HTML by default. To add a Vite
bundle, generate the frontend files alongside the auth starter.

```rust
let scaffold = rf_breeze::BreezeScaffold::new(".")?;
let options = rf_breeze::InstallOptions::default();
scaffold.install(&options).await?;
scaffold.install_frontend(&options).await?;
```

The opt-in installer creates `package.json`, `package-lock.json`, the Vite config,
the CSS and JavaScript entry, and `src/breeze_frontend.rs`. Existing customized
files are preserved. In an existing Node application, merge the supplied Vite
entry and config with your packages. For a starter generated before this
integration, merge the updated dashboard controller before adding the mount.

Use Node 22 LTS (22.13 or later in that line) or Node 24 LTS. Run from the
generated project's root.

```sh
npm ci --ignore-scripts --no-audit --no-fund
npm run build
```

With an already populated local npm cache on the build host, add `--offline`
to `npm ci`. Keep optional npm dependencies enabled so Vite installs its native
components for the build host. Build the frontend before deploying the Rust
application.

Add `rf-vite` from the same RustForge checkout to the generated application's
Cargo dependencies. Declare the generated module and wrap the authenticated
router before serving it.

```rust
mod breeze_frontend;

// After routes::auth::connect(...) or routes::auth::auth_routes(...).
let router = breeze_frontend::mount(router, "public/build").await?;
```

Deploy the entire `public/build` directory, including `.vite/manifest.json`.
If the runtime working directory differs, pass an absolute build path.
For a container build, include the generated `package-lock.json` in the Node
build context and copy the entire `public/build` directory into the runtime
stage. Check your application's `.dockerignore` for lockfile or build-directory
patterns. The Rust runtime serves manifest-listed assets from the same origin
and needs neither Node nor a CDN. Startup fails with a diagnostic if the
manifest or an advertised asset is missing or invalid.

The Vite mount adds local CSS and JavaScript to the protected dashboard and
profile. Registration, login, recovery, and email verification keep their
existing server-rendered pages. The starter has no frontend runtime framework
or embedded Vite development service.

## React, Vue, and Svelte starters

Generate the authentication modules and one of the Inertia client variants.

```rust
use rf_breeze::{BreezeScaffold, ClientFrontend, InstallOptions};

let scaffold = BreezeScaffold::new(".")?;
let options = InstallOptions::default();
scaffold.install(&options).await?;
scaffold.install_client_frontend(&options, ClientFrontend::React).await?;
```

Use `ClientFrontend::Vue` or `ClientFrontend::Svelte` to select the other
frameworks. Each variant includes a complete npm lockfile, a Vite config,
the client entry and profile forms, and the Rust mount module.
Run `npm ci --ignore-scripts --no-audit --no-fund` and `npm run build` in the
generated project. Add `rf-inertia` and `rf-vite` from the same RustForge checkout
to the generated application's Cargo dependencies.

```rust
mod breeze_client;

let state = routes::auth::connect_state(config, &database_url, Some(mail)).await?;
let router = breeze_client::mount(state, "public/build").await?;
```

The protected dashboard and profile use Inertia 3 browser navigation and
share the existing session, verification and profile endpoints. Login,
registration and recovery use the server-rendered Breeze forms. The HTML
shell loads fingerprinted assets from the application origin, and the Rust
server uses the manifest fingerprint for asset-version negotiation. When
adopting the client in an existing Breeze application, merge the generated
`auth_routes_with_pages` entry point into the app's auth routes to preserve
the application's custom session policies.
[Laravel starter kits](https://laravel.com/docs/13.x/starter-kits)

Run all three client variants in Chrome with the browser and npm environment
variables described below:

```sh
cargo test --offline --locked -p rf-breeze --test generated_browser -- \
  --ignored --exact generated_inertia_starters_navigate_in_headless_chrome
```

### Optional Inertia server rendering

Run `npm run build:ssr` after `npm run build`. The SSR build emits
`bootstrap/ssr/ssr.js` independently of the browser asset directory.
The compiled Node server runs without `node_modules` at runtime.

Enable the `ssr` feature on the generated application's `rf-inertia` Cargo
dependency and start the renderer with `npm run serve:ssr`. It binds to
loopback and defaults to port 13714. Then use the generated mount:

```rust
let renderer = rf_inertia::ssr::SsrConfig::new("http://127.0.0.1:13714/render");
let router = breeze_client::mount_with_ssr(state, "public/build", renderer).await?;
```

The renderer receives authenticated page props. Keep its endpoint private.
Document requests receive server-rendered HTML and the browser hydrates it.
Inertia visits still use JSON. A failed render uses the client bootstrap.

## Tests

The `generated_starter_works_over_http` test installs and compiles an independent
Cargo application. It starts a real loopback server and checks anonymous guards,
email confirmation, remember cookies, session persistence, logout, password
reset, and profile writes. It uses a local notification sink. Set
`RF_BREEZE_TEST_POSTGRES_URL` to a disposable loopback database to run the same
browser workflow against PostgreSQL.

```sh
cargo test -p rf-breeze --test generated_starter --offline --locked -- --ignored --nocapture
```

`RF_BREEZE_GENERATED_TARGET` can point to a separate target directory to reuse
the consumer's Cargo cache.

The separate Chrome test submits the generated starter's rendered forms in a real
browser. It registers and signs in a synthetic account, opens the protected
dashboard and profile, restarts the generated server on the same origin, and
checks that logout revokes the original session. It uses a temporary SQLite
database and Chrome profile with password recovery and email verification
disabled.

Install compatible Chrome and ChromeDriver locally and make Python 3 available.
Set `RF_BREEZE_PYTHON` to override the executable (`python` on Windows,
`python3` elsewhere).
Set `RF_BREEZE_CHROMEDRIVER` to the ChromeDriver executable. Use
`RF_BREEZE_CHROME_BIN` when Chrome is outside its normal installation path.
The generated app's dependencies must already be in Cargo's local cache.

```sh
cargo test --offline --locked -j 1 -p rf-breeze --test generated_browser -- \
  --ignored --exact generated_starter_authenticates_in_headless_chrome
```

To run the generated production-assets browser test, set
`RF_BREEZE_NPM_CLI` to your installed npm's `npm-cli.js`, set
`npm_config_cache` for an already populated cache if needed, and put `node`
on PATH. The test builds twice offline, removes `node_modules`, and checks
the CSS and JavaScript running in Chrome.

```sh
cargo test --offline --locked -j 1 -p rf-breeze --test generated_browser -- \
  --ignored --exact generated_vite_starter_serves_production_assets_in_headless_chrome
```

## License

[MIT](https://opensource.org/license/mit) OR [Apache-2.0](../../LICENSE-APACHE)

Generated Inertia SSR servers bind to `127.0.0.1`. Set `RF_INERTIA_SSR_PORT`
to select the local port. The Rust SSR client uses RustForge TLS for remote
HTTPS renderers and rejects redirects and non-loopback plaintext endpoints.
