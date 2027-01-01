# Quick Start

## Try RustForge without a server

The [script guide](Scripts.md) targets development revision `44b7502`.
Follow the [script setup](Scripts.md#run-your-first-script) and save this
minimal version as `crates/rf/examples/users.rs`.

```rust
use rf::script::*;

fn main() {
    DB::connection(":memory:");
    DB::statement("CREATE TABLE users (id INTEGER PRIMARY KEY)");
    DB::statement("INSERT INTO users (id) VALUES (1)");
    let users = DB::table("users").get();
    assert_eq!(users.len(), 1);
}
```

Run `cargo run --locked -p rf --no-default-features --features sqlite --example users`.
A successful run exits silently.

## Start a web application

Run the blog example from the root of a [RustForge checkout](Installation.md).

```sh
cargo run --locked -p blog-slice
```

The example serves a JSON API on `http://127.0.0.1:3000` and uses in-memory SQLite. The database starts empty on each run.

In a second terminal, create a post and then read it back.

```sh
curl -i http://127.0.0.1:3000/posts \
  -H 'Content-Type: application/json' \
  --data '{"title":"Hello","body":"World","admin":true}'

curl -i http://127.0.0.1:3000/posts
curl -i http://127.0.0.1:3000/posts/1
```

The first request returns HTTP 201 with `{"id":1,"title":"Hello","body":"World"}`. The validation rules pass only `title` and `body` to the model. The database assigns the ID. The two GET requests return the post as a list and as a single object, respectively.

| Request | Response |
| --- | --- |
| `GET /posts/999` | 404 |
| `POST /posts` with malformed JSON | 400 |
| `POST /posts` with valid JSON missing `body` | 422 |

Run the same flow in-process with `cargo test --locked -p blog-slice`. The [example source](../../examples/blog-slice/src/main.rs) uses `rf::app()` to exercise the router and request middleware directly. See the [Laravel-style syntax guide](Laravel-Syntax.md) for the controller and async API, or [Installation](Installation.md) to build your own app against the checkout.
