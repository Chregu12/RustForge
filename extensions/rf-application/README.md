# foundry-application

Application layer orchestration for Foundry Core

## Overview

This crate is part of the RustForge framework, providing essential functionality for building modern web applications in Rust.

## Features

- Type-safe and performant
- Async/await support with Tokio
- Seamless integration with other RustForge components
- Production-ready implementations

## Installation

Add this to your `Cargo.toml`:

```toml
[dependencies]
foundry-application = { path = "../foundry-application" }
```

## Usage

```rust
use foundry-application::*;

// Example usage here
```

## SQLite authentication scaffold

Run `foundry make:auth --sqlite` in the application. The default `make:auth`
command generates endpoints that report HTTP 501 after validation. The SQLite
variant reports HTTP 501 until the application installs its backend.

Add these dependencies to the **generated application**, alongside its existing
`rf-api`, `rf-plugins`, `axum`, `serde`, and `serde_json` dependencies. The example
paths assume a sibling RustForge checkout. Use the same RustForge version or
checkout for all RustForge crates.

```toml
[dependencies]
rf-auth = { path = "../RustForge/crates/rf-auth" }
rf-web = { path = "../RustForge/crates/rf-web", features = ["session-sqlite"] }
sqlx = { version = "0.9.1", default-features = false, features = ["runtime-tokio", "sqlite"] }
tokio = { version = "1", features = ["rt", "sync"] }
```

Create a private directory for the SQLite database, then configure the backend
while constructing the application's HTTP router. Use the same database and
namespace for workers on the same host. Set the last argument to `false` only
for local HTTP development.

```rust
use crate::app::http::{kernel, routes::auth};

async fn build_router(server: rf_api::HttpServer) -> Result<axum::Router, rf_api::error::HttpError> {
    let backend = auth::AuthBackend::open("private/accounts.sqlite", "my-app", true).await?;
    Ok(auth::with_backend(kernel::build(server), backend))
}
```

Fetch `GET /auth/csrf` and send `data.csrf_token` in the `X-CSRF-TOKEN` header
with the session cookie for `POST /auth/register`, `POST /auth/login`, and
`POST /auth/logout`. Registration accepts passphrases of at least 15 characters
with an input limit of 1,024 bytes. The length policy follows the guidance for
single-factor passwords. [NIST SP 800-63B-4](https://pages.nist.gov/800-63-4/sp800-63b/authenticators/#passwords)

Registration stores an Argon2id password hash and uses a SQLite uniqueness
constraint on the normalized email. Login rotates the
session and returns the account ID. Fetch a new CSRF token after login or
logout. `GET /auth/me` returns the account ID for a current session, and
logout returns HTTP 204 after session revocation. The cookie is HttpOnly,
SameSite=Lax, and Secure when HTTPS is enabled.

Application handlers can extract `Extension<AuthBackend>` and call
`backend.authenticated_user_id().await?` to resolve the signed-in account.
The session layer applies to the installed router. The generated auth routes
carry session-bound CSRF protection. Apply that layer to any additional
cookie-authenticated routes that modify state. In long-running deployments, call
`backend.prune_expired_sessions().await` periodically to reclaim expired rows.

The `generated_foundry_sqlite_auth_crate_passes` test dispatches the actual
generator and compiles its output as an independent Cargo project. Inside the
generated project, `sqlite_auth_requires_startup_configuration` checks HTTP
501, and `configured_sqlite_auth_persists_accounts_and_revokes_sessions_across_restarts`
checks CSRF, account uniqueness, rejected and accepted passwords, rotation,
logout, and replay of the old cookie after reopening the database.

```bash
cargo test -p rf-application --test generated_foundry_scaffold --offline --locked \
  generated_foundry_sqlite_auth_crate_passes -- --ignored --nocapture
```

Set `RF_FOUNDRY_GENERATED_TARGET` to a different Cargo target directory to
reuse the generated project's build cache. It uses an isolated temporary
target by default.

## Documentation

For detailed documentation, run:

```bash
cargo doc --package foundry-application --open
```

## License

This project is licensed under the MIT OR Apache-2.0 license.

## Contributing

Contributions are welcome! Please see the main RustForge repository for guidelines.

## Part of RustForge

This crate is part of [RustForge](https://github.com/RustForge/RustForge), a comprehensive full-stack application framework for Rust.

## Database setup

`foundry database:create` provisions MySQL or MariaDB using its administrator
connection, verifies the application account, and saves the URL to `.env`
after both operations succeed. For PostgreSQL it checks an existing database
and account. `foundry database:create --validate-only` checks the stored URL
without changing it.

The command uses the shared SQLx transports for provisioning and validation.
Network setups use TLS 1.3 with pure ML-KEM-768 and full certificate and
hostname verification. For a privately signed certificate, pass its issuing
CA with `--ssl-ca=/absolute/path/to/ca.pem`. The command records that CA
path in the generated URL so later application connections use it too.
See the [ORM transport guide](../../crates/rf-orm/README.md#database-transport)
for compatible server configuration and Cargo patch requirements.

Use `--local-plaintext` only for an explicitly chosen loopback fixture.
To validate an existing local fixture, put `sslmode=disable` for PostgreSQL
or `ssl-mode=disabled` for MySQL or MariaDB in the stored URL.

```bash
cargo test --locked -p rf-application --lib database_setup
bash scripts/test-database-setup-mysql.sh
bash scripts/test-db-tls-mysql.sh
```

To run the provisioning test against a disposable MySQL TLS listener, set
`RF_DATABASE_SETUP_MYSQL_PORT` to its mapped loopback port,
`RF_DATABASE_SETUP_MYSQL_PASSWORD` to its administrator password, and
`RF_DATABASE_SETUP_MYSQL_CA` to the issuing CA file. The fixture's certificate
must identify `localhost`.

```bash
cargo test --locked -p rf-application --lib mysql_setup_provisions_and_verifies_a_disposable_database -- --ignored
```
