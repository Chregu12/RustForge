# Develop a JSON API with RustForge

Use the [blog example](02-building-a-blog/README.md) to test a small HTTP
contract before adding authentication or deploying an application.

## Define the HTTP contract

Use resource URLs and select behavior with the HTTP method. The blog uses
these routes.

| Method | Path | Successful response |
| --- | --- | --- |
| GET | `/posts` | 200 with a JSON array |
| POST | `/posts` | 201 with the stored post |
| GET | `/posts/{id}` | 200 with one post |

[The controller](../../examples/blog-slice/src/main.rs) calls
`validate! { title: string.max(100), body: string }?` before creating a row.
Only validated fields reach the model. Keep values such as the record owner
or access level under server control. Use a typed response or
[API resource transformer](../COOKBOOK.md#12-api-resource-transformers) when
the public response needs fewer fields than the database row.

## Try the error paths

From the checkout root, run `cargo run --locked -p blog-slice`. In another
terminal, send a malformed body, an incomplete post and an invalid ID.

```sh
curl -i http://127.0.0.1:3000/posts \
  -H 'Content-Type: application/json' --data '{"title":'

curl -i http://127.0.0.1:3000/posts \
  -H 'Content-Type: application/json' --data '{"title":"Missing body"}'

curl -i http://127.0.0.1:3000/posts/not-an-id
```

| Case | Expected response |
| --- | --- |
| Malformed JSON | 400 |
| Valid JSON missing required `body` | 422 with field errors |
| ID that cannot be parsed as an integer | 404 |
| Integer ID for a missing post | 404 |
| JSON request body over 10 MiB | 413 |

`AppResult` lets the controller propagate errors with `?`. The router's
request capture rejects malformed JSON before the handler runs. Read the
[validation error body](../wiki/Laravel-Syntax.md#422-error-shape) when mapping
errors to client-side fields.

## Test the router

```sh
cargo test --locked -p blog-slice
```

The tests build the router with `rf::app()` and send requests through it.
That exercises route matching, request capture, validation and storage
together. See the [test source](../../examples/blog-slice/src/main.rs) for
request construction and JSON assertions.

## Add application requirements

- **Authentication.** Follow the [JWT route middleware example](../wiki/Laravel-Syntax.md#protecting-routes)
  and [run the reference application's tests](../../examples/reference-app/README.md#test-the-running-api)
  for authenticated writes. Add authorization checks for operations that
  depend on ownership or role.
- **Throttling and browser clients.** See [rate limiting, security headers and CORS](../COOKBOOK.md#13-rate-limiting-security-headers-and-cors).
- **API documentation.** The optional [rf-swagger extension](../../extensions/rf-swagger/README.md)
  shows how to serve an OpenAPI document through Axum.
- **Deployment.** Review the [production checks](../PRODUCTION_READINESS.md#before-approving-a-deployment)
  before opening write routes to a network.
