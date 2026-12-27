# Quick Start

Build a small blog-post API end-to-end using only the stable DX surface.
After completing this guide you will have a running HTTP server that persists
posts in SQLite, validates input, and returns JSON — written in a handful of
lines that mirror the `examples/blog-slice` reference in the repository
(that example ships an integration test and runs in CI).

Estimated time: ~15 minutes.

---

## Prerequisites

- Rust >= 1.96.0 (see [Installation](Installation.md))
- The `rf` crate added to your project (see [Installation → Adding RustForge](Installation.md#add-rf-to-an-existing-project))

---

## Step 1 — Create a new Rust project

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

Run the same flow in-process with `cargo test --locked -p blog-slice`. The [example source](../../examples/blog-slice/src/main.rs) uses `Application::from_routes` to exercise the router and request middleware directly. See the [Laravel-style syntax guide](Laravel-Syntax.md) for the controller and async API, or [Installation](Installation.md) to build your own app against the checkout.
