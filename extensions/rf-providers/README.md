# Service providers

Use `rf/providers` in a RustForge application or depend directly on
`rf-providers`. A provider registers bindings and can run a boot hook after
all eager registrations. The container supports transient factories,
application singletons and request-scoped services. A provider can defer
registration until the first lookup by returning keys from `provides` or
`provides_types`.

## Publish a provider from a library

Export a public type that implements `Default` and `ServiceProvider`.

```rust
use rf_providers::{async_trait, Application, Result, ServiceProvider};

pub struct Catalog;

#[derive(Default)]
pub struct CatalogProvider;

#[async_trait]
impl ServiceProvider for CatalogProvider {
    async fn register(&self, app: &mut Application) -> Result<()> {
        app.container().singleton_type(|| Catalog).await;
        Ok(())
    }
}
```

Declare the type relative to your library root in its `Cargo.toml`.
Nested paths such as `services::CatalogProvider` work too. Each path
segment must be a plain ASCII Rust identifier.

```toml
[package.metadata.rustforge]
providers = ["CatalogProvider"]
```

## Discover providers in an application

Add the library as a normal dependency. Enable the `providers` feature on
`rf`. Inside the application package, resolve dependencies and generate
the registry before the first build.

```sh
cargo fetch
forge package:discover
forge package:discover --check
cargo build --locked
```

The discovery command uses [Cargo metadata](https://doc.rust-lang.org/cargo/commands/cargo-metadata.html)
offline. It selects active, direct dependencies for the specified platform,
respects crate renames and skips build, development and transitive dependencies.
It orders packages by package name and alias and keeps the declared order
within each package. It never invokes a package-specific installer. Review
package code and the generated registry as part of dependency updates.

```rust
use rf::providers::{discover_packages, Application as Providers};

let services = discover_packages!(Providers::new());
let application = application.with_providers(services).await?;
```

The macro includes `bootstrap/cache/providers.rs` at compile time. For a
standalone container, call `services.boot().await?` directly. To pass custom
settings to a provider, exclude its package from discovery and call
`.provider(configured_provider)` on the builder yourself.

## Application settings

```toml
[package.metadata.rustforge]
dont-discover = ["vendor-catalog"]
discover-providers = true
```

Exclusions use Cargo package names even if the dependency was renamed.
`["*"]` disables discovery for every package. With `console-runner = 1`,
`discover-providers = true` refreshes the default registry on `forge optimize`.
These keys belong to the same metadata table as the runner version.

For reproducible builds, use `forge package:discover --locked` after fetching
the locked dependencies. In CI, `--check` requires an up-to-date lockfile
and fails on a missing or stale registry. Generate it in a build step or
commit it with the application. Regenerate when dependencies, features,
targets or provider declarations change. A registry already compiled into a
binary remains in effect until the next build.

Pass the same `--features`, `--no-default-features` or `--all-features`
selection as the application build. Discovery checks `--target`, `CARGO_BUILD_TARGET`,
the [Cargo build target](https://doc.rust-lang.org/cargo/reference/config.html#buildtarget)
and finally the host. Set a single target explicitly for multi-target
builds and custom config includes. Use separate worktrees when
building different registries concurrently.

See the [end-to-end project](../../crates/forge-cli/tests/package_discovery.rs),
[container lifecycle](tests/lifecycle.rs) and
[HTTP integration](../../crates/rf/tests/providers_http.rs).

## Contracts and contextual injection

With `rf/providers` enabled, `rf::App` resolves services from the current
request or an explicit job scope. A contract is an ordinary Rust trait.
Typed bindings, contextual providers and constructors are checked by the compiler.

```rust
use rf::providers::{inject, Container, Lifetime, Result};
use std::sync::Arc;

trait Transport: Send + Sync { fn region(&self) -> &str; }
struct Regional(&'static str);
impl Transport for Regional { fn region(&self) -> &str { self.0 } }

struct Export { limit: Arc<usize>, driver: Arc<dyn Transport> }
inject!(Export { limit: usize } contracts { driver: dyn Transport });

async fn configure(root: &Container) -> Result<()> {
    root.bind_if(Lifetime::Singleton, || 500usize).await;
    root.bind_contract::<dyn Transport>(Lifetime::Singleton, || Arc::new(Regional("us"))).await;
    root.bind_for::<Export, dyn Transport>(Lifetime::Scoped, || Arc::new(Regional("eu"))).await;
    let export = root.construct::<Export>().await?;
    assert_eq!(export.driver.region(), "eu");
    assert_eq!(*export.limit, 500);
    Ok(())
}
```

`App::construct::<Export>().await` uses the same resolver in an HTTP handler.
`instance` overrides constructor injection. `bind_if` atomically installs a
default. `extend` decorates existing typed registrations. `resolving` observes
successful lookups and `rebinding` observes replacements. Child scopes inherit
a snapshot of the registration rules. Group named services with
`container.tag("reports", ["sales", "stock"]).await` and use
`App::tagged("reports").await?` to resolve the complete ordered set.

The [contract tests](tests/contracts.rs) and [HTTP scope tests](../../crates/rf/tests/providers_http.rs)
exercise these behaviors. The [Laravel container guide](https://laravel.com/php/docs/13.x/container)
describes the corresponding application patterns.
