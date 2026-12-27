# rf-swagger

OpenAPI, Swagger UI and ReDoc integration for RustForge on Axum 0.8.
[utoipa 6](https://crates.io/crates/utoipa)

## API

- A convenience re-export of `utoipa` and `utoipa::ToSchema`
- `OpenApiBuilder` — a metadata builder (`title`, `version`, `description`, `contact`, `license`)
  that produces a `utoipa::openapi::OpenApi` via `build()`
- `swagger_ui(openapi)` — wraps the passed spec in a `SwaggerUi` router (Swagger UI + JSON endpoint)
- `redoc(openapi)` — wraps the passed spec in a `Redoc` router

## Quick start

Adjust the path to your checkout. Existing callers using utoipa 4 need
to update their annotations and spec types to utoipa 6.

```toml
[dependencies]
rf-swagger = { path = "../rf-swagger" }
utoipa = { version = "6", features = ["axum_extras"] }
axum = "0.8"
```

```rust
use rf_swagger::{redoc, swagger_ui};
use utoipa::OpenApi as UtoipaOpenApi;

#[utoipa::path(get, path = "/health", responses((status = 200, description = "OK")))]
async fn health() -> &'static str { "ok" }

#[derive(OpenApi)]
#[openapi(paths(health))]
struct ApiDoc;

// 3. Mount the documented API and its documentation
let spec = ApiDoc::openapi();
let app = axum::Router::<()>::new()
    .route("/users", axum::routing::get(list_users))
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

## License

MIT OR Apache-2.0
