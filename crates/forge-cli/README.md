# Forge CLI

Forge creates a standalone Cargo application with an HTTP server, a migration
runner and an application console. Install the CLI from the same checkout as
the framework.

```sh
cargo install --locked --path crates/forge-cli
forge new my-api --template api --framework-path "$PWD"
cd my-api
cargo test
forge migrate run
forge serve --host 127.0.0.1 --port 8000
```

In PowerShell use `--framework-path $PWD.Path`. The optional `--template api`
adds a shared posts collection. The default web template serves a welcome
page and health probes. Both projects use SQLite by default. The generated
tests use in-memory SQLite and run separately from the configured database.

The local starter builds with file storage and a database queue. It skips
the AWS SDK. Add `"storage-s3"` to the `rf` dependency's feature list if
your project needs `S3Config` or `S3Storage`. Update the project's lockfile
before building the deployment image with `--locked`.

Forge uses the checkout it was built from, or an explicit `--framework-path`
or `RF_FRAMEWORK_PATH`. The project includes local Cargo overrides for the
ML-KEM database transports. Keep the checkout available during the build.
For compatibility tests only, `--legacy` selects the older Git tag
`v1.0.0-rc.2` without this policy, middleware or database worker.

## Create a small example app

Use `--minimal` to generate the blog example with one `rf` dependency. The
framework dependency and transport overrides use paths relative to the app
on the same volume. Across Windows drives or network shares, Forge warns
and writes absolute paths. Update those paths if you move the checkout.

```sh
forge new ../my-blog --minimal --framework-path "$PWD"
cd ../my-blog
cargo run
```

The example creates its table and serves `GET /posts`, `POST /posts` and
`GET /posts/{id}` on `127.0.0.1:3000`. Set `PORT` to change the loopback port.
By default the example uses in-memory SQLite. For persistent posts, pass
`--minimal --postgres` and set `DATABASE_URL` to a dedicated PostgreSQL database
before starting the app. For an authenticated, deployable API with migrations,
use `forge new my-api --template api`.

## Verify an existing project

Cargo reads dependency patches from the workspace root. Run the following
commands in the application workspace. Use the same RustForge checkout
that supplies your `rf` dependency. For a fresh checkout of an application
with a lockfile, fetch the dependencies before the offline check.

```sh
forge tls:install --dry-run --framework-path /path/to/RustForge
forge tls:install --framework-path /path/to/RustForge
cargo build
cargo fetch --locked
forge tls:install --check --framework-path /path/to/RustForge
```

Review the manifest and lockfile changes together. The installer refuses
conflicting patches. The check resolves the locked, offline Cargo graph
including all features. See the [transport guide](../rf-tls/README.md)
for trust roots, allowed groups and optional transports. A public-facing
ingress needs compatible client and server configurations.

## Try the posts API

On loopback in local development without a signing key, insert and read a post.

```sh
curl -i -H 'Content-Type: application/json' --data '{"title":"Hello"}' http://127.0.0.1:8000/api/posts
curl -i 'http://127.0.0.1:8000/api/posts?limit=10'
```

Send the next page's `after` value from `meta.next_after` until it is null.
Use `GET`, `PUT`, `PATCH` or `DELETE` on `/api/posts/{id}`. Changes require a
title of 1–255 characters after trimming. The server checks the table on
`/health/ready` and returns 503 before migration. `/health/live` and `/health`
check the HTTP process.

In production, including behind a loopback reverse proxy, set
`APP_ENV=production` and export `DATABASE_URL`. An API listener in production
or on a non-loopback interface also requires `JWT_SECRET`, a fresh 32-byte
secret encoded as 64 hexadecimal characters. Setting it enables Bearer
authentication in development too. Use TLS and a trusted issuer with
`rf::services::auth::JwtManager` and short-lived `Claims`. The hexadecimal
text is the signing key. A positive user ID grants read access to **all**
posts. Only an `editor` can write. The starter does not issue credentials.
Add ownership checks before using this data model for private records.
See the [reference app](../../examples/reference-app) for per-account access.

## Generate code and migrate

```sh
forge make model ReadingNote --migration
forge make controller ReadingNoteController --api
forge make test ReadingNotes
forge migrate status
forge migrate run
forge db seed
cargo test
```

The model exposes `create`, `page`, `list`, `find`, `update` and `delete`.
Generated modules compile with the application. Mount the controller in
`src/lib.rs` after reviewing the route and its access policy. The
[generator tests](tests/new_project.rs) exercise registration and execution.

Use `sqlite://database/app.sqlite?mode=rwc` or a dedicated PostgreSQL database.
In each directory under `src/migrations`, supply `up.sql` and `down.sql`.
PostgreSQL uses the corresponding `up.postgres.sql` and `down.postgres.sql`
when available. Migration and seeding commands run inside a transaction.
PostgreSQL serializes cooperating writers in the current schema.

- `forge migrate rollback --step 2` rolls back the last two batches.
- `forge migrate rollback-batch 3` selects a specific batch.
- `forge migrate refresh --seed` rolls back registered migrations, reapplies
  them and invokes `DatabaseSeeder`. Select a custom seeder with `--seeder`.
- `forge migrate fresh` drops application tables and views in the current
  schema, **including queue data**. Reserve it for disposable databases.
  PostgreSQL refuses schemas containing partitions or partitioned tables.
- `forge db seed --class ReadingNoteSeeder` invokes a registered seeder.
  The API template includes an idempotent welcome post in `DatabaseSeeder`.

Production changes to migrations and seeds require `--force`. Back up and
test recovery before modifying a deployed schema.

### Generate a JSON:API resource

```sh
forge make:resource ReadingNote --json-api
forge make:resource Author --json-api --collection
```

The command registers the projection in `src/resources/mod.rs`. The optional
collection wrapper projects multiple records. In a local starter Forge uses
the same framework path for the `rf-api-resources` dependency. Existing files
and dependency declarations are preserved. Authorize the record before
rendering it. Supply allowed attributes and relation loaders explicitly
and apply the same authorization rules to included records. The
[HTTP fixture](tests/fixtures/starter_json_api.rs.in) demonstrates field
selection, links, includes and lazy evaluation after project relocation.

## Discover service providers

Run `forge package:discover` after fetching Cargo dependencies to generate
`bootstrap/cache/providers.rs`. Include it with
`rf::providers::discover_packages!` before boot. Use
`forge package:discover --check` in CI to detect a missing or stale file.
Set `discover-providers = true` in `[package.metadata.rustforge]` to refresh
the default registry during `forge optimize`. The
[provider guide](../../extensions/rf-providers/README.md) covers declarations,
exclusions, cross compilation and Cargo features.

## Run the application console

Commands run the application binary in the project directory. A generated
project opts in through `package.metadata.rustforge` in `Cargo.toml`.
Use `forge --help` or `forge aliases` for command discovery.

```sh
forge route:list --json
forge optimize
forge optimize --clear
forge cache forget daily-report
forge mail:test reader@example.test
forge tinker --execute 'models::post::Post::list(&db).await?.len()'
```

`optimize` builds the release program and saves typed settings and the route
inventory under `bootstrap/cache`. Refresh these files after configuration
or route changes. Environment values for `HOST` and `PORT` take precedence.
The route index serves the console. HTTP handlers remain compiled Rust.
`cache forget` uses the same file store as `app::file_cache()`.
`mail:test` writes to the local mailbox under `storage/mail`.
Run `tinker` only with trusted Rust. Each expression is a Cargo program with
the current account's permissions. Database writes persist across invocations.

## Process jobs

```sh
forge queue install
forge queue dispatch 731 --queue exports
forge queue work --queue exports --once
forge queue failed
```

The sample writes `storage/reports/731.txt` atomically. Use `queue listen`
for continuous processing. Stop it with Ctrl+C, SIGTERM on Unix or Ctrl+Break
on Windows. Interrupted reservations may repeat. Implement idempotent jobs,
run the worker under a supervisor and set process memory limits there.
`--tries` and `--timeout` cap a job's configured budget. Diagnose failures
before using `queue retry ID`. `queue flush` permanently deletes failed
jobs. Restrict the queue and age with `--queue` and `--hours` and supply
`--force` in production.

See [deployment artifacts](../../extensions/rf-deploy/README.md) for
`forge deploy generate`, Compose and Kubernetes.

## Operate running workers and schedulers

Use `--connection` to select a named connection from the application's
`config/queues.json`. Pause one queue, a connection or the whole deployment.
The operator commands let active jobs finish before a worker exits.

```sh
forge queue:pause --connection database --queue default
forge queue:status --connection database --queue default
forge queue:continue --connection database --queue default
forge queue:restart --all
forge queue:monitor --connection database --queue default --max 100
```

`forge schedule:pause`, `schedule:continue`, and `schedule:interrupt`
control the generated scheduler. The starter documents local operator
state, the optional shared Redis store and the managed process runner.

## Interactive generators and custom commands

Omit the model, controller or migration name to use an interactive terminal.
The same options have explicit command forms for unattended builds.

```sh
forge make:model ReadingNote --migration --soft-deletes --without-timestamps
forge make:controller ReadingNoteController --api --routes
forge migrate run
forge route:list --path reading_notes
forge make:command ExportNotes --command notes:export
forge app:list --json
forge app:notes:export --help
forge app:notes:export --isolated
```

Soft deletion adds a nullable deletion time to the generated SQLite and
PostgreSQL migrations. The model excludes deleted rows from ordinary queries
and updates. Use `find_with_trashed`, `restore` or `force_delete` when needed.
The optional controller registration adds the REST handlers to the same
inventory used by the router and route cache. A starter predating
`ControllerRoutes` needs a manual merge of its `routes()` list.

A generated command lives under `src/commands`. Its registered definition
supplies a Clap command and a typed asynchronous handler. Project execution
requires a starter with `command-runner = 1` in the Cargo metadata. With
`--isolated`, a simultaneous invocation using the same project lock returns
status 75. The lock is local to the shared filesystem.

The full
[starter test](tests/new_project.rs) builds, relocates and tests a project
using the current framework.

## Install and publish package files

`forge package:make catalog-tools --framework-path /path/to/RustForge --install`
creates and installs a library. Check `forge package:list --json`, then preview
the file changes with `forge vendor:publish --package catalog-tools --dry-run`.
See the [package guide](../../extensions/rf-package-dev/README.md) for groups,
application overrides, migrations, backups and runtime hooks.

## Persistent HTTP workers and formatting

For applications generated with `--framework-path` from the current
checkout, `forge octane:install` creates `config/octane.json`. Start
with `forge octane:start --workers 2`. In another terminal use
`forge octane:status --json`, `forge octane:reload` or `forge octane:stop`.
The [HTTP worker guide](../../extensions/rf-octane/README.md) describes
pool limits, shared tables, application lifecycle, signals and `--watch`.

Use `forge pint --test` in CI and `forge pint --dirty` for local changes.
See [formatting options](FORMAT.md) for configuration and exit codes.

## Run scheduled tasks

Register your application's tasks in `src/schedule.rs`. The generated
project's README describes the `rf_scheduler::Task` trait and the optional
`schedule-redis` feature for deployments that share schedules across hosts.

```sh
forge schedule:list --json
forge schedule:run
forge schedule:work
```

Invoke `schedule:run` once per minute from cron or supervise
`schedule:work` as a long-running process. A project-local lock prevents
both commands from running concurrently in the same directory. Stop
`schedule:work` with Ctrl-C or SIGTERM on Unix.
