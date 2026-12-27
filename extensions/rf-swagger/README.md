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

Add to `Cargo.toml`:

```toml
[dependencies]
rf-swagger = { path = "../rf-swagger" }
utoipa = { version = "6", features = ["axum_extras"] }
axum = "0.8"
```

Annotate your handlers, derive the spec, then pass it to rf-swagger:

```rust
use rf_swagger::{redoc, swagger_ui};
use utoipa::OpenApi as UtoipaOpenApi;

// 1. Annotate handlers
#[utoipa::path(
    get,
    path = "/users",
    responses((status = 200, description = "list of users"))
)]
async fn list_users() -> &'static str { "[]" }

// 2. Collect into an OpenApi struct
#[derive(utoipa::OpenApi)]
#[openapi(paths(list_users))]
struct ApiDoc;

// 3. Mount the documented API and its documentation
let spec = ApiDoc::openapi();
let app = axum::Router::<()>::new()
    .route("/users", axum::routing::get(list_users))
    .merge(swagger_ui(spec.clone()))
    .merge(redoc(spec));
```

## Using OpenApiBuilder

`OpenApiBuilder` covers the `info` block only. To add paths, use utoipa derive and merge:

```rust
use rf_swagger::OpenApiBuilder;

let info_spec = OpenApiBuilder::new("My API", "1.0.0")
    .description("My great API")
    .contact("Alice", "alice@example.com")
    .license("MIT", "https://opensource.org/licenses/MIT")
    .build();
```

## License

MIT OR Apache-2.0
