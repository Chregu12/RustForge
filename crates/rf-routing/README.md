# rf-routing

Build Axum routes from typed Rust handlers or from the shared RustForge route
facade. Configure controller groups, route middleware, model lookups, and
public URLs before serving the compiled router.

## Controllers and route middleware

```rust
use axum::{extract::Path, http::StatusCode, middleware::Next};
use rf_routing::RouteFacade as Route;

let routes = Route::registry();

routes.bind_middleware("session", |request, next: Next| async move {
    // Example authorization policy. In an application, check a trusted identity.
    if request.extensions().get::<SignedIn>().is_none() {
        return axum::response::IntoResponse::into_response(StatusCode::UNAUTHORIZED);
    }
    next.run(request).await
});
routes.bind_middleware_group("browser", ["session"]);
routes.bind("Docs@show", |Path(path): Path<std::collections::HashMap<String, String>>| async move {
    path.get("topic").cloned().unwrap_or_else(|| "Documentation".to_owned())
});

Route::controller("Docs").middleware("browser").routes(|docs| {
    docs.get("/docs/{topic?}", "show")
        .where_param("topic", "[a-z]+")
        .name("docs.show");
});

let app = routes.try_build_router()?;
# struct SignedIn;
# Ok::<(), rf_routing::RouteBuildError>(())
```

Controller actions can receive Axum extractors and can each bind typed state
using `bind_with_state`. Nested groups inherit prefix, route names, controller,
middleware, and domain. Named middleware groups expand in declaration order.
`bind_middleware_parameters` receives arguments from descriptors such as
`permission:edit,post`. `without_middleware` excludes a concrete middleware,
group, or parameterized alias. Missing bindings, middleware cycles, duplicate
routes, and malformed constraints fail at startup.

Trailing optional path segments use `{topic?}`. A route can constrain whole
decoded parameters with `where_param`. Use `where_number`, `where_alpha`,
`where_alphanumeric`, `where_uuid`, `where_ulid` or `where_in` for common
patterns. `GlobalRouter::set_parameter_pattern` supplies a default whenever a
registered route captures that parameter. The route's own constraint takes
precedence. A failed match returns 404 before the controller or its authorization
and database middleware run. A separate Axum router can still be merged for
application-wide layers. [Laravel 13 route constraints](https://laravel.com/docs/13.x/routing#regular-expression-constraints)

For scoped models, bind an asynchronous resolver with `bind_scoped_model`
and include its name after authorization middleware. It receives decoded path
parameters and request extensions, so a query can constrain a child by parent
and caller. Controllers extract the resolved model with `Extension<T>`.
Missing models return 404. The resolver can also return an application error.

An exact domain wins over a named leftmost subdomain and an unconstrained
route for the same path and method. `domain("{account}.example.test")` captures
the label in `Extension<DomainParams>`. Resolve tenant identity and membership
with your application policy. [Laravel routing](https://laravel.com/docs/13.x/routing) ·
[Laravel middleware](https://laravel.com/docs/13.x/middleware) ·
[Laravel controllers](https://laravel.com/docs/13.x/controllers)

## Public and signed URLs

Use `registry.url_generator(public_origin, signing_key)` to snapshot named
routes from a registry. For ordinary links, `absolute_route` uses the configured
HTTP(S) origin and `route_with_query` emits a relative link. Required path
parameters must be provided by the caller or through `default_parameter`.
Unused parameters become encoded query values. An application serving several
public domains can give each domain a generator with its own configured origin.

`signed_route` signs the origin, path, query, and optional expiry.
`relative_signed_route` signs the path and query for links deliberately shared
across origins. Both use HMAC-SHA256. Install `require_signed_route` with an
absolute or relative `SignedRouteVerifier` to reject invalid signatures before
a handler runs. An allowlist of unsigned presentation parameters is optional.
`add_previous_signing_key` supports rotation between HMAC keys.

**Upgrade:** Reissue links produced by the earlier RustForge signed URL
implementation. Previously generated signatures cannot be used after this
change. Use independent, high-entropy application keys. Keep a signing key
available for as long as its issued HMAC links are valid.
[Laravel signed URLs](https://laravel.com/docs/13.x/urls#signed-urls)

### Behind a reverse proxy

Define the public origin with its external HTTPS scheme and any nondefault
port. Configure the ingress to overwrite `X-Forwarded-Host` and
`X-Forwarded-Proto`, and include a nondefault port in `X-Forwarded-Host`.
Allow the actual transport addresses of the ingress, and mount this layer
outside domain dispatch and signature validation.

```rust
use axum::middleware::from_fn_with_state;
use rf_routing::{trusted_ingress, TrustedIngress};
use std::net::SocketAddr;

let policy = TrustedIngress::new(
    ["https://downloads.example.test:8443"],
    ["192.0.2.40".parse()?],
)?;
let app = app.layer(from_fn_with_state(policy, trusted_ingress));
axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await?;
```

The middleware checks the direct connection's peer address from Axum
`ConnectInfo`. It rejects missing, multiple, or disallowed forwarded origins
from trusted peers. Origin-resolution headers from other peers are removed.
Use ingress network controls when the origin server should be reachable only
through the ingress. The signed-route middleware uses the original mount path
for nested routers. Keep any path prefix visible to the application.

```sh
cargo test --locked -p rf-routing --test signed_domain_routing --test trusted_ingress_http
cargo test --locked -p rf-route-facade --test dispatch_http
```

Licensed under MIT OR Apache-2.0.


### Singleton controller resources

Register resources with one instance per parent through the same controller
and middleware bindings as other facade routes.

```rust
use rf_routing::{ControllerAction, RouteFacade};

RouteFacade::api_singleton("people.thumbnail", "Thumbnails")
    .parent_parameter("people", "person")
    .creatable()
    .middleware_for(ControllerAction::Store, "editor")
    .register()?;
# Ok::<(), rf_routing::SingletonRouteError>(())
```

The example registers GET, POST, PUT, PATCH and DELETE at
`/people/{person}/thumbnail`. Web singletons add the edit form and, when
creatable, the creation form. Use `destroyable` to add DELETE by itself.
Multiple verbs for update share the same named route. Use `register_with` for an
isolated registry, or `register_in` to inherit a facade group's prefix, domain
and middleware. Explicit parent parameters are available for irregular names.
[Laravel 13 singleton controllers](https://laravel.com/docs/13.x/controllers#singleton-resource-controllers)
