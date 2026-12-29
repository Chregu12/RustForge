# Application services in RustForge

The [capability inventory](LARAVEL_13_PARITY.md) tracks application behavior.
This guide identifies the public entry points, lifecycle boundaries and tests.
Enable only the `rf` features an application needs. `rf/full` includes the
features named here. PostgreSQL and SQLite feature stores have separate flags.

## Boot, resolve and serve

| Upstream guide | How to use it | What to check |
| --- | --- | --- |
| [Container](https://laravel.com/php/docs/13.x/container), [providers](https://laravel.com/php/docs/13.x/providers) and [contracts](https://laravel.com/php/docs/13.x/contracts) | With `providers`, register concrete types or Rust trait implementations and choose transient, request or singleton lifetimes. Use contextual dependencies, ordered tags, decorators and resolution hooks. A deferred provider boots on first demand. The Axum extractor and the facade see the same scoped instance. | [Construction and resolution](../extensions/rf-providers/tests/contracts.rs), [provider lifecycle](../extensions/rf-providers/tests/lifecycle.rs), [request and job scopes](../crates/rf/tests/providers_http.rs), [built-in facade tests](../crates/rf-facades/tests/builtin_facades.rs). |
| [Packages](https://laravel.com/php/docs/13.x/packages) | `forge package:make` creates a provider. `forge package:discover` reads direct Cargo dependencies for the selected features and target. Use `--check` to detect an out-of-date registry. `forge vendor:publish` installs selected resources. With `packages`, mount routes and load the resource snapshot at boot. A failed reload preserves the previous snapshot. | [CLI discovery](../crates/forge-cli/tests/package_discovery.rs), [publication](../extensions/rf-package-dev/tests/publish.rs) and [live routes](../crates/rf/tests/package_http.rs). See the [package guide](../extensions/rf-package-dev/README.md) for aliases, exclusions and publishing. |
| [Errors](https://laravel.com/php/docs/13.x/errors), [logging](https://laravel.com/php/docs/13.x/logging) and [context](https://laravel.com/php/docs/13.x/context) | Configure `Exceptions` and `LogChannels` on `Application`. Stacks select destinations and severity thresholds. The request context separates public metadata from hidden values. Queue propagation uses the job envelope. The [error package](../crates/rf-errors/README.md) explains opt-in reporters, safe public pages and local diagnostics. | [Errors and panics through Axum](../crates/rf/tests/exception_channels_http.rs), [concurrent file output](../crates/rf-logging/tests/structured_logs.rs) and [job traces](../crates/rf/tests/job_trace_http.rs). A failing destination must not suppress the other destinations. |
| [Pennant](https://laravel.com/php/docs/13.x/pennant) | Use `feature-flags` with application-owned storage. Register resolvers at build time, discover them at startup and resolve a feature for a typed scope. Persistent stores support atomic first assignment and rich JSON values. Explicit snapshots select which values a template can access. | [Discovery](../extensions/rf-feature-flags/tests/discovery.rs), [assignment](../extensions/rf-feature-flags/tests/rich_values.rs), [Tera snapshots](../extensions/rf-feature-flags/tests/view_snapshot.rs), [application isolation](../crates/rf/tests/feature_flags_http.rs) and [durable stores](../extensions/rf-feature-flags/tests/persistent_flags_http.rs). Enable `feature-flags-postgres` or `feature-flags-sqlite` in the application. |

Rust type identities and Cargo metadata define these boundaries. After installing
a new package, rebuild the application. A request-local container does not move
into an unrelated Tokio task. Pass selected state explicitly or create a new
job scope. Keep mutable per-request values out of singletons.

## Console and data helpers

| Upstream guide | RustForge interface | Verification |
| --- | --- | --- |
| [Artisan](https://laravel.com/php/docs/13.x/artisan) | Create project commands with `forge make:command`. Inspect the generated command registry with `forge app:list --json`. The project binary owns the handlers. The [command guide](LARAVEL_13_COMMANDS.md) also covers scheduled commands, workers and the embedded console. | [Generated applications](../crates/forge-cli/tests/new_project.rs) |
| [Prompts](https://laravel.com/php/docs/13.x/prompts) | `console` exposes `Prompts` and `Question`. Text entry supports editing, validation and transformed results. Selection and search use stable IDs. Explicit noninteractive policy handles unattended execution. Missing required credentials stop the command. | [Scripted terminal input, output and redaction](../extensions/rf-console/tests/prompts.rs) |
| [Helpers](https://laravel.com/php/docs/13.x/helpers) and [strings](https://laravel.com/php/docs/13.x/strings) | With `helpers`, use `rf::Arr` for typed JSON paths, `rf::Str::of` for owned chains and `rf::Number` for per-instance formatting. Use integer minor units for money. The [helper guide](../extensions/rf-helpers/README.md) describes Unicode, path and spelling behavior. | [Facade tests](../extensions/rf-helpers/tests/facades.rs), [redirects, flash input and request memoization](../crates/rf/tests/helpers_http.rs) |
| [Collections](https://laravel.com/php/docs/13.x/collections) | `rf::collect` wraps an iterator. Select keyed collections when order and keys matter. Lazy iterators let a caller bound a stream before materializing results. Array and collection paths share a traversal engine. | [Keyed, eager and lazy operations](../crates/rf-collections/tests/operations.rs), [paths](../crates/rf-collections/tests/data_paths.rs) and [API examples](../crates/rf-collections/README.md) |
| [Localization](https://laravel.com/php/docs/13.x/localization) | With `localization`, share a read-only `I18n` catalogue and obtain an `AcceptLanguage` extractor for each request. Negotiate supported languages and set `Content-Language` and `Vary` on the response. | [Concurrent requests](../crates/rf/tests/localization_http.rs) |

### Public helper inventory

Run `python3 -B scripts/check-laravel13-helpers.py` from the workspace root.
It builds public Rust documentation and checks [535 index entries](../scripts/laravel13-helpers.json)
from the [helper](https://laravel.com/php/docs/13.x/helpers),
[string](https://laravel.com/php/docs/13.x/strings) and
[collection](https://laravel.com/php/docs/13.x/collections) guides.

| Index | Entries | Rust entry points |
| --- | ---: | --- |
| Array and data helpers | 63 | `arr`, `misc::head`, `misc::last` |
| Number formatting | 21 | `Number` |
| Paths, URLs and application helpers | 76 | `rf::helpers`, `rf_global_helpers` and application services |
| Strings | 98 | `str`, translations and the fluent constructor |
| Fluent strings | 120 | `Stringable` |
| Collections | 157 | `Collection`, `KeyedCollection`, `LazyCollection` |

The index checks names and public locations. Use the
[typed collection tests](../crates/rf-collections/tests/typed.rs),
[helper contract tests](../extensions/rf-helpers/tests/application_values.rs) and
[application integration tests](../crates/rf/tests/application_helpers.rs)
for behavior. Rust generics preserve value types. Trait metadata and extension
methods are declared at compile time with `uses_traits!` and `collection_macro!`.
`dd!` and `dump!` are Rust macros. Applications supply the encryption key ring,
clock and request-scoped services where the function signature requests them.
The index does not test every combination of arguments or PHP type coercions.

## Processes, workers and deployment

- [Concurrency](https://laravel.com/php/docs/13.x/concurrency) supports ordered
  [inline and spawned tasks](../crates/rf-core/tests/concurrency.rs).
  Independent executables can receive typed JSON through stdin and return a
  typed result via `JsonWorker`. The worker executable must implement that
  protocol. Arbitrary closures and in-process references cannot cross the
  process boundary. [Deferred HTTP work](../crates/rf/tests/deferred_jobs_http.rs)
  has different durability guarantees from a persistent queue.
- [Process execution](https://laravel.com/php/docs/13.x/processes) supports
  native arguments, environment settings, concurrent output capture, deadlines,
  cancellation and streaming pipelines. Opt into `managed_tree` for a Unix
  process group or Windows Job Object. Use [process tests](../crates/rf-core/tests/process.rs)
  and [task-local fakes](../crates/rf-core/tests/process_fake.rs). A child that
  deliberately escapes an OS containment boundary needs a separate sandbox.
- [Octane](https://laravel.com/php/docs/13.x/octane) corresponds to the
  [Axum worker pool](../extensions/rf-octane/README.md). Generated applications
  can install, start, inspect, reload and stop it. A drain deadline bounds
  shutdown, including active streams. Test [pool rotation, HTTP/2 and draining](../extensions/rf-octane/tests/runtime.rs)
  and the [generated command lifecycle](../crates/forge-cli/tests/new_project.rs).
- [Pint](https://laravel.com/php/docs/13.x/pint) corresponds to the
  [Forge formatter](../crates/forge-cli/tests/format.rs). Project rules invoke
  rustfmt. Test changed-file selection against a merge base, untracked files
  and preservation of the Git index. The [web guide](LARAVEL_13_WEB.md) covers
  asset builds and Mix.
- [Envoy](https://laravel.com/php/docs/13.x/envoy) maps to [local workflows](../extensions/rf-envoy/tests/workflows.rs)
  and [approved remote tasks](../extensions/rf-envoy/tests/agent.rs).
  Follow the [operator guide](../extensions/rf-envoy/README.md) for client
  certificates, server identities and task allowlists. The [TLS exercise](../scripts/test-envoy-tls.py)
  checks rejection of classic and hybrid key exchange. An explicit external
  SSH command uses the operator's SSH policy. It is outside this guarantee.
- [Deployment](https://laravel.com/php/docs/13.x/deployment) includes
  [local Linux staging](LINUX_STAGING.md), [Kubernetes configuration](../examples/reference-app/k8s/README.md)
  and a [PostgreSQL outage exercise](../scripts/reference-app-recovery.py).
  Production ingress, client compatibility, recovery objectives and capacity
  depend on the target installation.

## Run focused checks

Run these commands from the workspace root with a configured Rust toolchain.
The focused checks need permission to open local sockets. Backend-specific and
ignored tests have additional prerequisites in their package guides.

```sh
cargo test --locked -p rf --no-default-features --features helpers,localization,providers,packages,feature-flags --test helpers_http --test localization_http --test providers_http --test package_http --test exception_channels_http --test feature_flags_http
cargo test --locked -p rf-core --test concurrency --test process --test process_fake
cargo test --locked -p rf-helpers -p rf-collections -p rf-console -p rf-octane
cargo test --locked -p forge-cli --test format --test package_discovery
```
