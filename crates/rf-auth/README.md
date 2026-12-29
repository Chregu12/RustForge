# rf-auth

rf auth for RustForge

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
rf-auth = { path = "../rf-auth" }
```

## Usage

```rust
use rf-auth::*;

// Example usage here
```

## JWT rollout

`JwtManager` signs access and refresh JWTs with distinct protected `typ`
headers. Use `validate_token` for bearer requests and
`validate_refresh_token` only in a refresh endpoint. Reload current user
status and roles before issuing an access token after refresh. This manager
handles signing and validation. Applications that require single-use refresh
tokens need server-side storage and rotation.

Upgrade every issuer and verifier together. JWTs issued by older versions
used a shared generic type, so both validators require fresh tokens from a
new sign-in after the upgrade. Applications that share secrets with another
issuer should dedicate a signing key to this manager.

## Named guards and password hashing

Every `Auth::guard(name)` has its own request-local account and remember
flag. Configure a provider with `Auth::guard(name).set_provider(provider)`.
An unconfigured named guard cannot use another guard's credentials. The
default guard is `web`. Selecting a guard on the manager also changes
which identity the unqualified facade methods use.

`PasswordHasher::bcrypt(cost)` and `PasswordHasher::argon2id(memory_kib,
iterations, lanes)` configure the stored hash. Use
`PasswordHasher::argon2i` for Laravel's `argon` driver. `verify_configured` enforces
the configured algorithm. Use `verify` when accepting supported hashes during
a supervised algorithm migration. After a successful comparison,
`needs_rehash` identifies mismatched algorithms and work parameters.
Bcrypt hashing rejects passwords over 72 bytes. For automatic upgrades in
`Auth::attempt`, implement the provider's `rehash_with` and
`replace_password_hash` methods. The persistent auth-scaffolding login flow
also upgrades verified hashes atomically with session issuance.

## Persistent verification and recovery

Use `persistent_email_confirmation_routes` for browser clients. Opening
the emailed link shows a confirmation form for the matching authenticated
account and address revision. Submitting the form marks the account verified.
The `persistent_email_verification_routes` entry point supports existing
clients that redeem with GET. Keep the supplied non-caching response policy
and configure delivery and request throttles for the application.

Use `persistent_password_reset_routes_with_policy` with `ResetPolicy` to
configure token lifetime, resend cooldown and the application's password hasher.
Call `require_confirmation()` to enforce the additional
`new_password_confirmation` JSON field. The default reset route retains its
15-minute, Argon2id settings. The reset store must advance credential versions
on password and address changes.

## Documentation

For detailed documentation, run:

```bash
cargo doc --package rf-auth --open
```

## License

This project is licensed under the MIT OR Apache-2.0 license.

## Contributing

Contributions are welcome! Please see the main RustForge repository for guidelines.

## Part of RustForge

This crate is part of [RustForge](https://github.com/RustForge/RustForge), a comprehensive full-stack application framework for Rust.
