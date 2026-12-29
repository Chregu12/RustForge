# rf-authorization

Use `gates::Gate<U>` for named abilities and `policies::PolicyRegistry` for
actions on models. Register each model and account type pair explicitly.
Build the gate and registry at application startup and share them across
requests. Pass the account for each request to the relevant check.

## Gate and policy decisions

Boolean checks still work. Use `Decision::DenyAsNotFound` when a denial
should hide the existence of an object. A `before` hook can decide early.
Returning `None` defers to the check. An `after` hook observes the result
and can fill in an undecided outcome. Explicit allow and deny results take
effect through the after phase. Missing gates, policies, unknown actions,
and checks that remain undecided all fail closed.

Gate hooks apply to registered named abilities. A resource policy can
implement its own `before`, `decide`, and `after` methods to inspect the
typed ability and loaded model. The default `decide` delegates to the
existing boolean methods. Fixed policy actions are represented by
`PolicyAbility`. These outcomes follow Laravel's hooks and not-found
denials, with explicit Rust type registration for model policies.
[Laravel 13 authorization](https://laravel.com/docs/13.x/authorization)

## Axum routes

Enable the optional `axum` feature. Before either authorization layer runs,
trusted authentication middleware must verify credentials, resolve the
account and its permissions from trusted state, and insert
`Authenticated::new(account)` into request extensions. Use the authenticated
account ID to load the principal. Request fields and asserted roles do not
establish identity.

A model route loads its resource once and gives the handler
`AuthorizedModel<User, Document>` with the exact principal and model that
the policy checked. The loader receives the authenticated account and the
typed route parameter. It should perform only the read needed to identify
the document and return `None` when the resource is absent.

```rust,ignore
use std::sync::Arc;
use axum::{middleware::from_fn, routing::post, Router};
use rf_authorization::{
    axum::{authorize_model, Authenticated, AuthorizedModel},
    policies::{PolicyAbility, PolicyRegistry},
};

// The application supplies User, Document, DocumentPolicy, and its data store.
let mut policies = PolicyRegistry::new();
policies.register(DocumentPolicy);

let update = authorize_model(
    Arc::new(policies),
    PolicyAbility::Update,
    move |principal: Authenticated<User>, document_id: i64| {
        let store = Arc::clone(&store);
        async move { store.load_document(principal.user(), document_id).await }
    },
);
let routes = Router::new()
    .route("/documents/{id}", post(update_document).route_layer(from_fn(update)))
    .route_layer(from_fn(authenticate_account));

// update_document takes AuthorizedModel<User, Document> and writes that document.
```

For model-free checks, wrap the route with
`from_fn(authorize_gate(gate, "manage-settings"))`. Gate handlers can use
`Authenticated<User>` to access the verified account.

Missing authentication gives HTTP 401. Denied or unconfigured ability checks
give HTTP 403. Missing resources and explicit not-found denials give HTTP 404.
The downstream handler runs only after authorization. When a write depends
on fields that can change concurrently, condition the write on the authorized
model's revision or repeat the permission check in the write transaction.

## Declare a model's policy

Enable the `macros` feature and put `#[use_policy(PolicyType)]` on the model.
The association is checked against `Policy<Model>` at compile time and selects
that policy's user type. The compiler rejects a second declaration on the
same model. For models defined in another crate, declare the association on
an application-owned resource type or use the explicit registry API.

With the `axum` feature, pass the configured policy once to
`authorize_policy_model` when building the router. Multiple routes can share
the same `Arc`. This path uses the declared type and the supplied instance
directly, including the same before and after hooks as the registry path.

```rust,ignore
use std::sync::Arc;
use axum::{middleware::from_fn, routing::post, Router};
use rf_authorization::{
    axum::{authorize_policy_model, Authenticated, AuthorizedModel},
    policies::{Policy, PolicyAbility},
    use_policy,
};

#[use_policy(DocumentPolicy)]
struct Document {
    owner: u64,
}

struct Account {
    id: u64,
}

struct DocumentPolicy {
    updates_enabled: bool,
}

impl Policy<Document> for DocumentPolicy {
    type User = Account;

    fn update(&self, account: &Account, document: &Document) -> bool {
        self.updates_enabled && account.id == document.owner
    }
}

let update = authorize_policy_model::<Document, _, _, _>(
    Arc::new(DocumentPolicy { updates_enabled: true }),
    PolicyAbility::Update,
    move |account: Authenticated<Account>, id: u64| {
        let store = Arc::clone(&store);
        async move { store.load_document(account.user(), id).await }
    },
);
let routes = Router::new()
    .route("/documents/{id}", post(update_document).route_layer(from_fn(update)))
    .route_layer(from_fn(authenticate_account));
```

The write handler takes `AuthorizedModel<Account, Document>`. The outer
authentication layer and the resource loader follow the trust boundaries
described above. This path handles actions on a loaded model. Configure
model-free abilities with the gate layer or the explicit policy API.
[Laravel 13 policy registration](https://laravel.com/docs/13.x/authorization#registering-policies)

## Authorize a handler

Enable `axum` and `macros` and use `#[authorize]` on an async handler.
For a gate, name the ability and an `AuthorizedGate<User>` argument.
For a model policy, name a `PolicyAbility` variant and an
`AuthorizedModel<User, Model>` argument. Use that argument's account and
resource inside the action.

```rust,ignore
use axum::http::StatusCode;
use rf_authorization::{
    authorize,
    axum::{AuthorizedGate, AuthorizedModel},
};

#[authorize(gate = "manage-settings", using = allowed)]
async fn settings(allowed: AuthorizedGate<Account>) -> StatusCode {
    update_settings(allowed.user()).await;
    StatusCode::NO_CONTENT
}

#[authorize(policy = Update, using = allowed)]
async fn update(allowed: AuthorizedModel<Account, Document>) -> StatusCode {
    update_document(allowed.user(), allowed.model()).await;
    StatusCode::NO_CONTENT
}
```

Configure authentication on the outside and apply
`from_fn(authorize_gate(gate, "manage-settings"))` or the model layer
(`authorize_model` or `authorize_policy_model`) on the protected route.
The layer evaluates the configured gate or policy and attaches the proof
with the checked ability. The handler accepts a proof for its exact ability
and verified principal. A missing identity yields 401. Missing or
mismatched proofs yield 403, even when a differently configured layer
allowed the request. Model loading and policy not-found responses retain
their 404 behavior.

With `#[controller]`, bind the same typed Axum layers through
`RouteFacade::registry().bind_middleware_layer` and apply their aliases as
method middleware. Put the authentication alias on the controller so it
runs first.

```rust,ignore
let routes = RouteFacade::registry();
routes.bind_middleware("authenticate", authenticate_account);
routes.bind_middleware_layer(
    "update-document",
    from_fn(authorize_policy_model::<Document, _, _, _>(
        Arc::new(policy),
        PolicyAbility::Update,
        load_document,
    )),
);

#[controller(prefix = "/documents")]
#[middleware("authenticate")]
impl DocumentsController {
    #[route(POST, "/{id}")]
    #[middleware("update-document")]
    #[authorize(policy = Update, using = authorized)]
    async fn update(authorized: AuthorizedModel<Account, Document>) -> StatusCode {
        update_document(authorized.user(), authorized.model()).await;
        StatusCode::NO_CONTENT
    }
}

DocumentsController::register_routes();
let app = RouteFacade::router()?;
```

Laravel's controller attribute selects and installs the `can` middleware
and can use implicit model binding. RustForge uses explicit route layers
and typed model loaders. The annotation checks one gate or one loaded
model proof at the action boundary, after Axum's parameter extraction and
before the handler body. A class-only policy action can be expressed as a
configured named gate.
[Laravel 13 controller authorization attributes](https://laravel.com/docs/13.x/controllers#authorization-attributes)

## Migration

Existing boolean Gate and Policy methods remain available. Unimplemented
policy methods now deny access. Add explicit methods for any reads or writes
that should be permitted. Per-account and per-model middleware uses the
instance-based gate and registry. Legacy static Gate and PolicyService
entry points remain available for their existing explicit-user calls.
Exhaustive matches on `AuthorizationError` should handle the new
`NotFound` variant.

## Verification

```bash
cargo test --offline --locked -p rf-authorization --features axum,macros
```

The tests start temporary listeners on the IPv4 loopback interface. They
exercise status codes, trusted identity and model binding, and simultaneous
authorized and denied writes on Axum and facade routes. Doctests compile
the model and handler attributes and reject invalid associations, proof
arguments and action names. No database or external service is required.

## Bind an authenticated principal to a route policy

Add `bind_identity` between the authentication layer and the policy layer.
The outer layer verifies the browser session or bearer token and publishes
the typed identity to request extensions. The identity resolver loads the
current user and permissions. It receives verified credentials, so it can
look up the account without reading request headers or body fields. The
resolver returns `Ok(None)` for an inactive account or `Err(status)` when the
lookup cannot complete. Gate and policy middleware share the single resolved
principal and the protected handler receives the exact authorized model.

In a RouteFacade controller, register the authentication layer and the
identity resolver by name. Put their `#[middleware("...")]` declarations
on the controller in that order. An action's model middleware and
`#[authorize(policy = Update, using = proof)]` then consume the typed
`AuthorizedModel` proof. The
[loopback controller test](tests/axum_loopback.rs) composes these layers with
the JWT issuer, resolves current roles in application state, and verifies
that missing accounts and refresh credentials cannot reach the handler.
