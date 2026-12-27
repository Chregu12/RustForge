# Build a blog API with RustForge

The blog uses one model and three handlers to create, list and retrieve posts.
You can run it as shipped or [generate an editable copy](01-setup.md).
The [application source](../../../examples/blog-slice/src/main.rs) includes
router tests. The beginner path uses SQLite in memory and serves JSON on
loopback.

## Run the blog

From the root of the [framework checkout](../../wiki/Installation.md), run the
example.

```sh
cargo run --locked -p blog-slice
```

In a second terminal, submit a post. The JSON includes an extra `id` to show
which input reaches the model.

```sh
curl -i http://127.0.0.1:3000/posts \
  -H 'Content-Type: application/json' \
  --data '{"title":"Hello","body":"World","id":99}'
```

On a fresh server the response is HTTP 201 with a post containing `id: 1`.
`validate!` passes only `title` and `body` to the model, and SQLite assigns
the ID.

```sh
curl -i http://127.0.0.1:3000/posts
curl -i http://127.0.0.1:3000/posts/1
```

Both GET requests return HTTP 200. The list returns an array and the lookup
returns a single object. For error responses, follow the
[API tutorial](../03-api-development.md#try-the-error-paths).

## Read the application

- `Model!(Post: title, body)` declares the model. At startup,
  `DB::statement` creates the example's `posts` table.
- The controller lists posts with `Post::all()`, fetches one with
  `Post::findOrFail(id)` and creates one with `Post::create(data)`.
  `#[controller]` lets these methods use known async calls with or without
  explicit `.await`.
- `routes()` maps the URLs to handlers. `rf::run` starts the HTTP server
  with request capture enabled.

## Extend the example

The starter is intended for local development. It exposes anonymous writes
and its in-memory database loses posts when the process stops. Start with a
[persistent database](01-setup.md#use-postgresql), then see
[migrations and test data](../../wiki/Laravel-Syntax.md#migrations-and-test-data)
and [authenticated writes in the reference application](../../../examples/reference-app/README.md#test-the-running-api).
The reference application also covers private uploads and deployment.
