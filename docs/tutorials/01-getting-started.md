# Getting started with RustForge

Run a small JSON API, then generate an application you can edit independently.
Both paths use the `rf` crate from this checkout.

## Installation

Install the Rust toolchain pinned by the repository. If you already have the
checkout, run the remaining commands from its root.

```sh
rustup toolchain install 1.96.0
git clone https://github.com/Chregu12/RustForge.git RustForge
cd RustForge
```

The [installation guide](../wiki/Installation.md) covers existing projects and
PostgreSQL. The API in this tutorial is available in the checkout.

## Run the example

```sh
cargo run --locked -p blog-slice
```

In another terminal, call the API.

```sh
curl -i http://127.0.0.1:3000/posts
```

On a fresh run, the response is HTTP 200 with an empty JSON array. To write a
post, follow the [blog walkthrough](02-building-a-blog/README.md). Stop the
example with Ctrl-C before starting the generated app on the same port.

## Creating your first project

From the checkout root, choose a new sibling directory and run the minimal
generator.

```sh
cargo run --locked -p forge-cli -- new ../my-blog --minimal
cd ../my-blog
cargo run
```

Edit `src/main.rs` to change the routes, controller or startup schema.
`Cargo.toml` points to the framework checkout with a relative path.
`rust-toolchain.toml` selects the toolchain. Cargo updates the starter lockfile
on the first build. Subsequent builds can use `--locked`.

## Your first route

Open `src/main.rs` and find this line in `routes()`.

```rust
Route::get("/posts/{id}", Posts::show).name("posts.show");
```

The path matches an ID segment, the function is the executable handler and
`posts.show` is the name used for URL generation. The controller reads the ID
with `input::<i64>("id").or_404()?`. RF captures request input before running
the handler. A matching path parameter takes precedence over the same key
in the body or query string.

### Optional await

In the generated app, `#[controller]` turns the methods on `Posts` into
async handlers. Its lookup can use either spelling.

```rust
// Inside Posts::show, using the id already read from the route.
Ok(json(Post::findOrFail(id)?))
```

```rust
Ok(json(Post::findOrFail(id).await?))
```

A standalone function can use `#[auto_await]`. The macros recognize known
calls at compile time. In ordinary async Rust, or for other async calls,
use `.await` explicitly. See [controller and standalone examples](../wiki/Laravel-Syntax.md#async-calls-outside-controllers)
for custom call names and macro arguments.

## Troubleshooting

- **Port already in use.** Stop the other example or change the address
  passed to `rf::run` and use the same port in your HTTP requests.
- **Cargo cannot find `rf`.** Check the path in the generated `Cargo.toml`
  and keep the referenced checkout available.
- **First build fails with `--locked`.** Run `cargo run` once in the generated
  directory so Cargo can finish resolving the application lockfile.

## Next steps

- [Build and run the blog](02-building-a-blog/README.md)
- [Test JSON routes and validation](03-api-development.md)
- [Read the RF API guide](../GETTING_STARTED.md)
