# rf-vite

Experimental Vite integration for RustForge. The optional
[Breeze frontend](../rf-breeze/README.md#optional-production-assets) generates
a Vite config and builds its assets before the Rust application starts.

For a server-rendered Axum application, use Vite's
[backend integration](https://vite.dev/guide/backend-integration.html) with
`base: '/build/'`, a JavaScript entry, and `build.manifest: true`. Emit
`assets/` and `.vite/manifest.json` in the same build directory.

```rust
let assets = rf_vite::ProductionAssets::load("public/build", "resources/js/app.js").await?;
let (head_tags, asset_routes) = assets.into_parts();
// Render head_tags in the HTML head and merge asset_routes into the root router.
```

The loader validates asset paths and takes a startup snapshot of the emitted
files. The returned router serves only manifest-listed files on `/build/`; it
does not expose the manifest or other project files. Head tags include the
entry module, module preload links for static imports, and their styles. The manifest is limited to
256 KiB. Assets are limited to 16 MiB each and 64 MiB across the build. Deploy a
trusted build directory and restart the application to load a new snapshot.
Production asset serving runs entirely in Axum. Read `assets.version()` before
consuming the loader to use its manifest fingerprint for Inertia navigation.

If the build manifest provides `integrity` metadata, the renderer includes it
on the corresponding scripts, stylesheets and module preloads. To use a CSP
nonce, obtain a fresh nonce from your application's middleware for each
response. Pass it to `assets.tags_with_nonce(&nonce)?`, use the same value
in the CSP header, and merge `assets.router()` at the application root. The
loader can be held in shared state. It keeps the nonce scoped to the generated
HTML for that request. [Laravel Vite tag attributes](https://laravel.com/docs/13.x/vite#script-and-style-tag-attributes)

The production browser test verifies that the browser executes the assets with
valid integrity data and rejects a module with the wrong digest. Set
`RF_REACTIVE_CHROMEDRIVER` to your local ChromeDriver executable, or set
`RF_REACTIVE_PLAYWRIGHT` to a local Playwright package with WebKit installed.

```sh
cargo test --locked -p rf-vite --test vite_production_browser -- --ignored
```

The older `ViteConfig` process and manifest helpers remain experimental.
`ViteManifest::script` and `link` encode file names as URL components and
convert relative Windows path separators to forward slashes. For an absolute
build directory, use `.with_public_base("/build")?` to choose the public
mount explicitly. The base must start with a single slash.

## Laravel Mix production assets

For an existing webpack project, call `mix.version()` in its Mix
configuration, then run `npx mix --production`. Point the Rust router at
the directory containing `mix-manifest.json` and the emitted files.

```rust
let assets = rf_vite::MixAssets::load("public").await?;
let script_url = assets.url("/js/app.js").expect("entry listed in Mix manifest");
let stylesheet = assets.url("/css/app.css").expect("entry listed in Mix manifest");
let app = app.merge(assets.router());
```

Render those URLs in script and stylesheet tags. The router snapshots
manifest-listed output and serves it under `/mix/` when the build's
`id` query value matches. URLs for missing or outdated assets return
404. Deploy webpack chunk and resource URLs according to your Mix setup.
`MixAssets::version()` provides a fingerprint of the loaded manifest.
[Laravel Mix versioning](https://laravel-mix.com/docs/6.0/versioning)

The build test uses Mix 6.0.49 with webpack 5.105.0. Set `RF_MIX_INSTALL` to the local `node_modules/laravel-mix` directory to
exercise a real Mix production build and loopback asset requests.

```sh
cargo test --locked -p rf-vite --test mix_build_http -- --ignored
```

## Opt-in local development

Use the same HTML head and router setup in both modes. Select development in
application startup code only when running a loopback-only backend. Pass its
actual bound address and the explicitly configured Vite address.

```rust
use rf_vite::{ViteAssetMode, ViteDevAssets};

let mode = if local_development {
    let vite = "127.0.0.1:5173".parse()?;
    ViteAssetMode::Development(ViteDevAssets::new(listener.local_addr()?, vite)?)
} else {
    ViteAssetMode::default()
};
let (head_tags, asset_routes) = mode.load("public/build", "resources/js/app.js").await?;
// Render the head tags and merge asset_routes at the application root.
```

The default mode loads the production manifest. Mode selection comes from the
application. The helper ignores `hot` files and environment variables. The
development mode emits the Vite HMR client and the entry module from the
explicit loopback origin. It accepts relative project source paths and does
not serve the filesystem or forward Vite requests through Axum. Use
`ViteDevAssets::link` for a separate CSS entry or import CSS in the module.

Use your existing local Vite installation. Set the dev base to `/` and the
build base to `/build/`. Configure CORS for the backend's exact origin.

```js
import { defineConfig } from 'vite';

export default defineConfig(({ command }) => ({
  base: command === 'serve' ? '/' : '/build/',
  publicDir: false,
  build: {
    manifest: true,
    outDir: 'public/build',
    rolldownOptions: { input: 'resources/js/app.js' },
  },
  server: {
    host: '127.0.0.1',
    port: 5173,
    strictPort: true,
    cors: { origin: 'http://127.0.0.1:3000' },
  },
}));
```

Run `node node_modules/vite/bin/vite.js` from that project. For an application
with a strict Content Security Policy, allow the exact Vite origin in
`script-src` and its local WebSocket in `connect-src` in development. Vite
injects styles when CSS is imported from a module. Scope any CSP allowance for
that behavior to local development. Production pages retain their normal CSP
and manifest-based assets. [Laravel 13 Vite integration](https://laravel.com/docs/13.x/vite#loading-your-scripts-and-styles) ·
[Vite backend integration](https://vite.dev/guide/backend-integration.html)

The existing `ViteConfig::dev_server` process helper also uses the project's
installed `node_modules/vite/bin/vite.js`. It uses a strict port on loopback and
resolves its `localhost` default to `127.0.0.1`. Its HTML helpers apply the
same entry-path checks.

### Local browser test

The default Rust tests require no browser or Vite installation. To run the
real SSR and hot-update test, put Node and Python 3 on PATH, set
`RF_VITE_LOCAL_CLI` to an already installed Vite 8 `bin/vite.js`, and set
`RF_VITE_CHROMEDRIVER` to a compatible local ChromeDriver. Use
`RF_VITE_CHROME_BIN` if Chrome is outside its default location. Set
`RF_VITE_PYTHON` to override the Python executable (`python` on Windows,
`python3` elsewhere).

```sh
cargo test --offline --locked -p rf-vite --test vite_development -- \
  --ignored --exact local_vite_development_renders_and_hot_updates_in_chrome
```
