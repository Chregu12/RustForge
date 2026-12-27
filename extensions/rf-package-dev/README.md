# RustForge packages

Rust libraries can export service providers and bundle local resources. The
[provider guide](../rf-providers/README.md) covers discovery from an active
Cargo graph. A package can also be mounted explicitly with `rf/packages`.

## Create and install a package

In a starter built against a local checkout, run these commands after fetching
its dependencies. Use the same checkout for both the project and the package.

```sh
forge package:make catalog-tools --framework-path /path/to/RustForge --install
forge package:discover
forge package:list --json --locked
forge vendor:publish --package catalog-tools --tag frontend --dry-run --json
forge vendor:publish --package catalog-tools --tag frontend
forge vendor:publish --tag settings
forge vendor:publish --all --check
```

`package:make` creates `packages/catalog-tools`. With `--install` it runs
`cargo add --offline --path`. A failed installation leaves the library in
place. Use `rf::providers::discover_packages!` to include the compiled provider
list in the application. Use `--features`, `--all-features` or `--target` to
match the dependency graph of a deployment. The CLI honors `dont-discover`,
renamed crates and conditional dependencies.

## Publish local resources

Add `rf-package.toml` next to the dependency's `Cargo.toml`. Resource names
resolve from this directory, including when the application is relocated.

```toml
name = "catalog-tools"
configs = ["config/catalog.toml"]
views = ["views"]
migrations = ["migrations/20261001121500_create_books_table"]

[assets]
icons = "artwork"

[tags]
settings = ["config"]
frontend = ["views", "translations", "public", "icons"]
schema = ["migrations"]
```

| Source | Application destination |
| --- | --- |
| Config files | `config/` |
| Timestamped migration folders | `src/migrations/` |
| View trees | `resources/views/vendor/catalog-tools/` |
| `lang/` | `lang/vendor/catalog-tools/` |
| `public/` | `public/vendor/catalog-tools/` |
| Named assets | `resources/vendor/catalog-tools/<group>/` |

`package:publish` and `vendor:publish` share a file planner. Existing files
are kept by default. `--force` replaces different files with a `.bak` copy.
`--existing` replaces only files that already exist. `--check` exits with an
error when the selected mode would change files. Preview and check require
a current lockfile. Duplicate targets, links, reserved names and existing
backup conflicts abort preflight. Replacements are atomic per file. Run
publication in a trusted build directory with one writer. A disk error can
leave a subset of the files published. Review migrations before running
`forge migrate run`.

## Use package resources at runtime

`Package::config_values` overlays application keys at the first level.
`Package::translations` merges a locale's JSON catalogue with app overrides.
`Package::view_file` selects the application's replacement for a template.

With the `runtime` feature, use `Module::new(package)` to register an Axum
router, named async commands, details for `about` and lifecycle callbacks.
Pass the modules to `Runtime::new` and mount the result through
`Application::with_packages`. Package views use Tera names such as
`catalog-tools::card.html`, including component templates. Host routes and
package routes receive the same registry via `Extension<Runtime>`.
`Runtime::run` accepts an explicit command name and an argument vector.

Use `Runtime::dispatch` for `PackageEvent::Optimize`, `Clear` or `Reload`.
A reload compiles replacement views and config before hooks run. The current
snapshot stays live if validation or a hook fails. Hooks should be idempotent
because external work performed by a prior hook cannot be rolled back here.

See the [HTTP application test](../../crates/rf/tests/package_http.rs),
[publication tests](tests/publish.rs) and
[Forge installation test](../../crates/forge-cli/tests/package_discovery.rs).

```sh
cargo test --locked -p rf-package-dev --all-features
cargo test --locked -p rf --features packages --test package_http
cargo test --locked -p forge-cli --test package_discovery -- --include-ignored
```
