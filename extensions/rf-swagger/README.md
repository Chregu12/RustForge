# rf-swagger

This experimental extension serves a utoipa 6 OpenAPI document through
Swagger UI and ReDoc on an Axum 0.8 router. It can be merged into
`rf::app()` before calling `rf::serve`. Describe each operation explicitly
with `#[utoipa::path]` and include it in `#[openapi(paths(...))]`.

## Quick start

Adjust the path to your checkout. Existing callers using utoipa 4 need
to update their annotations and spec types to utoipa 6.

```toml
[dependencies]
rf-swagger = { path = "../RustForge/extensions/rf-swagger" }
utoipa = "6"
axum = "0.8"
```

```rust
use axum::{Router, routing::get};
use rf_swagger::{redoc, swagger_ui};
use utoipa::OpenApi;

#[utoipa::path(get, path = "/health", responses((status = 200, description = "OK")))]
async fn health() -> &'static str { "ok" }

#[derive(OpenApi)]
#[openapi(paths(health))]
struct ApiDoc;

let spec = ApiDoc::openapi();
let app: Router = Router::new()
    .route("/health", get(health))
    .merge(swagger_ui(spec.clone()))
    .merge(redoc(spec));
```

| URL | Response |
| --- | --- |
| `/api-docs/openapi.json` | The supplied OpenAPI document |
| `/swagger-ui/` | Interactive view with bundled Swagger UI assets |
| `/redoc` | ReDoc HTML for the same specification |

Swagger UI assets come from a Cargo dependency, so the build needs no
additional JavaScript download. Check external script requirements for
ReDoc when serving documentation on an isolated network. Add access
controls to the documentation routes if the specification is private.

## Metadata

Use `OpenApiBuilder::new("Posts", "1.0").description("Post API").build()`
for a metadata-only document. For endpoint descriptions, use the derived
document in the example above.

## Verification

Run `cargo test --locked -p rf-swagger` from the workspace root. The
[router test](src/lib.rs) checks HTML and CSS responses and compares the
JSON response with the supplied specification. The crate example also
compiles as a documentation test.

Licensed under MIT OR Apache-2.0.
