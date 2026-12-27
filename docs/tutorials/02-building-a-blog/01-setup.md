# Set up your own blog project

Start from the [installation guide](../../wiki/Installation.md) and run the
generator from the RustForge checkout.

## Create and run the SQLite starter

```sh
cargo run --locked -p forge-cli -- new ../my-blog --minimal
cd ../my-blog
cargo run
```

Choose a new destination directory whose parent exists. The generator writes
`src/main.rs`, a toolchain file and a Cargo manifest with a path dependency
on the framework checkout. Run `cargo run` without `--locked` on the first
build in the generated directory. Keep the checkout where the manifest
expects it.

On a fresh run, `curl -i http://127.0.0.1:3000/posts` returns an empty list.
Try the [create and read requests](README.md#run-the-blog) to check the wiring.
Stop the app with Ctrl-C. In this starter, its in-memory SQLite data ends
with the process.

## Use PostgreSQL

Generate a different sibling directory from the framework checkout.

```sh
cargo run --locked -p forge-cli -- new ../pg-blog --minimal --postgres
cd ../pg-blog
```

Set `DATABASE_URL` to a dedicated development database using a
`postgres://` or `postgresql://` URL, then run `cargo run`. At startup the
app creates `posts` if it is missing, so the database role needs permission
to create the table. Repeat the [blog requests](README.md#run-the-blog).
Restart the app and fetch the same post to see that it persists.

Both starters accept public writes on loopback. Before exposing an app,
use [migrations](../../wiki/Laravel-Syntax.md#migrations-and-test-data) to
manage schema changes and [authentication middleware](../../wiki/Laravel-Syntax.md#protecting-routes)
to restrict writes. See the [reference application](../../../examples/reference-app/README.md)
for a tested setup with database configuration and HTTP probes.

## Troubleshooting

- If the database connection fails, check that the PostgreSQL service is
  running and that the URL and role grant access to the intended database.
- If you cannot bind port 3000, stop the previous app or change the address
  passed to `rf::run`.
- If the build fails, confirm that the relative `rf` path in `Cargo.toml`
  still points to the checkout and that Rustup has the pinned toolchain.
