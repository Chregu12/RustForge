# Precognition for JSON APIs

Precognition validates a draft request against the same rules as a normal
submission. It returns before running the handler, so a validation request
can check a registration form without creating a user. It uses the
request and success headers from [Laravel Precognition](https://laravel.com/docs/13.x/precognition).

## Enable a JSON endpoint

Attach `Precognition::json` to the method that accepts submissions. The
middleware validates the JSON body and gives the normal handler
`ValidatedData` containing the submitted fields covered by rules.
The handler can use that data without a second validation pass.

```rust
use rf::prelude::*;

fn registration_rules() -> ValidationRules {
    rules! {
        email: required | email,
        name: required | string,
    }
}

async fn register(data: ValidatedData) -> impl IntoResponse {
    // Persist a new registration here using the checked fields.
    json(data).status(StatusCode::CREATED)
}

fn main() -> std::io::Result<()> {
    Route::post("/api/users", register).middleware(Precognition::json(registration_rules));
    rf::run("127.0.0.1:3000")
}
```

Use `ValidatedData` in the handler and separate extractors for route parameters.
The middleware consumes the JSON body and validates body fields only.

## Protected endpoints

Place authentication and authorization outside the Precognition middleware.
Both submission and preview must pass the guards. To run JWT authentication
even before parsing the body, use a direct Axum router.

```rust
use std::sync::Arc;

use rf::prelude::*;
use rf::web::axum::{middleware::from_fn, routing::post, Router};

fn registration_rules() -> ValidationRules {
    rules! { email: required | email, name: required | string }
}

async fn register(data: ValidatedData) -> impl IntoResponse {
    json(data).status(StatusCode::CREATED)
}

fn protected_router(jwt: Arc<JwtManager>) -> Router {
    Router::new()
        .route(
            "/api/users",
            post(register).route_layer(from_fn(Precognition::json(registration_rules))),
        )
        .route_layer(from_fn(require_auth_with(jwt)))
}
```

`rf::app()` and `rf::run()` already install an outer request-capture layer.
It can reject malformed JSON or oversized captured bodies before per-route
guards and before Precognition can add response headers. With a direct Axum
router, the example above runs the guard first and then applies the Axum
JSON body limit. Keep writes in the handler, and keep validation rules
read-only. Outer middleware can still perform operations before validation.

## Preview from the browser

Send the same URL and HTTP method as the eventual submission. The
`Precognition-Validate-Only` header selects one or more comma-separated
top-level field names. Omit it to validate all fields. Include any other
values the selected rules depend on. The complete body remains available to
cross-field rules even when only one field is selected for validation.

```javascript
async function validateEmail(email) {
  const response = await fetch('/api/users', {
    method: 'POST',
    headers: {
      'Content-Type': 'application/json',
      'Precognition': 'true',
      'Precognition-Validate-Only': 'email',
    },
    body: JSON.stringify({ email }),
  });

  if (response.status === 204 && response.headers.get('Precognition-Success') === 'true') {
    return [];
  }

  if (response.status === 422 && response.headers.get('Precognition') === 'true') {
    const problem = await response.json();
    return (problem.errors.email ?? []).map(error => error.message);
  }

  throw new Error(`Email validation failed with HTTP ${response.status}`);
}

async function submitRegistration(email, name) {
  return fetch('/api/users', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ email, name }),
  });
}
```

A successful preview returns an empty `204` with `Precognition: true` and
`Precognition-Success: true`. A failed validation returns the same structured
RF `422` error envelope used by a normal submission. Preview responses are
marked `Cache-Control: no-store`. Responses from the opted-in middleware
vary on `Precognition` and preserve existing `Vary` values.

The JSON field selector accepts exact names, with no wildcard expansion or
file uploads. A malformed flag or an empty or unknown selector on a preview
returns `400`. A malformed JSON body or non-object body also returns `400`.
Bodies over the size limit return `413`, and an unsupported or missing
content type returns `415`. Normal submissions always validate the complete ruleset,
regardless of any field selector. An outer authentication or authorization
layer can reject the request before Precognition handles it. For a
cross-origin deployment, allow the request headers in CORS and expose
`Precognition` and `Precognition-Success` to browser JavaScript.
