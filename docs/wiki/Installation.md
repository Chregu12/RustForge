# Installation

Use Rust 1.96.0, the toolchain pinned by [`rust-toolchain.toml`](../../rust-toolchain.toml).

```sh
rustup toolchain install 1.96.0
git clone https://github.com/Chregu12/RustForge.git RustForge
```

The current [workspace version](../../Cargo.toml) is `1.0.0-rc.3` and has no release tag yet. These guides use the workspace checkout. The older `v1.0.0-rc.2` tag predates the controller and server APIs shown here.

## Run the example

From inside `RustForge`, follow the [Quick Start](Quick-Start.md). The example uses bundled in-memory SQLite.

## Create a sibling application

From the checkout, create a minimal blog API in a new directory.

```sh
cargo run --locked -p forge-cli -- new ../my-blog --minimal
cd ../my-blog
cargo run
```

Open [the post list](http://127.0.0.1:3000/posts) or use the
[Quick Start requests](Quick-Start.md). The database is in memory and resets
when you stop the process. The [reference application](../../examples/reference-app/README.md)
shows persistent SQLite and PostgreSQL.

The generator copies the [README application](../../README.md#the-complete-application)
into `src/main.rs`. It writes a local toolchain pin and seeds Cargo's first
dependency resolution with the checkout's lockfile. Cargo updates that copy
on the first run. Subsequent builds can use `cargo build --locked`.

The destination's parent must exist. Choose a new directory starting with
a lowercase letter. The command does not create a Git repository or commit
files. To use a different checkout with an installed `forge` binary, run
`forge new my-blog --minimal --framework /path/to/RustForge`.

## Start with PostgreSQL

From the framework checkout, generate a blog with the same routes and controllers.

```sh
cargo run --locked -p forge-cli -- new ../pg-blog --minimal --postgres
cd ../pg-blog
cargo run
```

Before `cargo run`, supply `DATABASE_URL` through the environment. Use a
`postgres://` or `postgresql://` URL for a dedicated database. The generator
does not copy connection credentials. Startup creates the `posts` table if
missing, so the database role needs permission to create it. Posts persist
after a restart. The starter listens on loopback and accepts anonymous
writes. Add [authentication](../../README.md#protect-a-route) and
[migrations](Laravel-Syntax.md#migrations-and-test-data) before exposing it.

The generated manifest uses `default-features = false` on `rf`. This selects
PostgreSQL and local files. See [build profiles](../../examples/reference-app/README.md#build-profiles)
for the SQLite and S3 options.

## Script dependencies

The [script guide](Scripts.md) targets development revision `44b7502`.
Follow the [script checkout instructions](Scripts.md#run-your-first-script)
for a complete example. Import `use rf::script::*;` in the script module.
Select `sqlite` for the in-memory examples and `artifacts` for `Crypt`.
The script revision uses the optional feature names `redis-cache`,
`database-queue` and `sqs-queue`. Check the manifest for your revision
before copying feature names between branches.

## Add RF to an existing project

For an application next to a directory named `RustForge`, add this entry
to the `[dependencies]` table in `Cargo.toml`. Adjust the relative path if
your checkout has a different name.

```toml
rf = { path = "../RustForge/crates/rf" }
```

Import `use rf::prelude::*;` in your application. The prelude supplies
the names that `Model!` and `validate!` use.
