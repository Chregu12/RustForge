# rf-feature-flags

RustForge's Pennant-style feature flags support global switches, explicit
user and group targeting, and deterministic percentage rollouts.

## Usage

```rust
use rf_feature_flags::FeatureFlags;

async fn configure() -> rf_feature_flags::FeatureFlagResult<()> {
    let flags = FeatureFlags::new();
    flags.set_percentage("checkout-v2", 12.5).await?;
    flags.enable_for_groups("checkout-v2", vec!["beta".to_owned()]).await?;
    assert!(flags.is_enabled_for_group("checkout-v2", "beta").await?);
    let _enabled = flags.is_enabled_for_user("checkout-v2", "account-42").await?;
    Ok(())
}
```

By default, flags are held in process memory. Global enablement overrides
targeting. A user check considers the explicit user list and the rollout.
A group check considers the explicit group list. Disabling the global
override preserves all targeting rules.

Evaluation uses the flag name and the exact UTF-8 identity. Reuse the same
stable identity on each request. Larger percentages include all identities
eligible at smaller percentages. At 0%, no identity is in the rollout, and
at 100%, every identity is. User and group overrides remain independent.
Configuration writes reject non-finite values and percentages outside
0–100, including writes through `set_config`.

### Rollout migration

Existing percentages keep their meaning. An identity can move cohorts when
upgrading from releases that used Rust's default hasher and whole-percent
buckets. The new SHA-256 bucket calculation has a versioned encoding and
supports fractional percentages across process restarts and database drivers.

## Persistent storage

Enable `storage-sqlite` for `SqliteFlagStorage` or `storage-postgres` for
`PostgresFlagStorage`. Supply an existing SQLx 0.9 pool and a namespace.
Use the same database and namespace across application instances. Distinct
namespaces isolate independent sets of flags.

```rust,ignore
use rf_feature_flags::{FeatureFlags, SqliteFlagStorage};
use std::sync::Arc;

let store = SqliteFlagStorage::new(pool, "storefront").await?;
let flags = FeatureFlags::with_storage(Arc::new(store));
flags.set_percentage("checkout-v2", 12.5).await?;
```

Use a file-backed SQLite pool with a busy timeout for concurrent writers.
For PostgreSQL, replicas also need a consistent schema search path. The
constructors create the `rf_feature_flags` and `rf_feature_values` tables if
needed and require the appropriate database permissions. The memory backend needs no database
features.

Built-in stores update one setting atomically. Concurrent writes to
different settings preserve both changes. Replacing the same user or group
list leaves one complete list according to the database's write order.
`set_config` replaces the whole rule. `enable` retains its existing
whole-rule replacement behavior and starts a globally enabled rule without
targeting. An update creates a new rule if its flag is absent. Custom stores
can override `FlagStorage::update` to provide atomic field updates.

## Verification

Run `cargo test -p rf-feature-flags --all-features` for the unit tests and
the file-backed SQLite HTTP fixture. To run the PostgreSQL HTTP fixture,
set `RF_FEATURE_FLAGS_TEST_POSTGRES_URL` to a dedicated test database whose
role can create a schema, then run:

```bash
cargo test -p rf-feature-flags --features storage-postgres \
  --test persistent_flags_http -- --ignored --exact postgres_feature_flags_http_persist_across_restarts
```

The HTTP tests exercise independent pools and reopen them to verify
durability. PostgreSQL uses a separate schema generated for each test run.
For the rich-value migration and concurrent-assignment regression, run:

```bash
cargo test -p rf-feature-flags --features storage-postgres \
  --test rich_values -- --ignored --exact postgres_rich_values_migrate_and_persist_across_pools_required
```

## Rich values

Store a JSON value for a flag globally or for an exact user or group. Use a
stable identity within your application's namespace. A user and a group with
the same identity are separate scopes.

```rust
use rf_feature_flags::{FeatureFlags, FlagScope};
use serde_json::json;

async fn purchase_button(flags: &FeatureFlags) -> rf_feature_flags::FeatureFlagResult<()> {
    flags.set_value("purchase-button", FlagScope::Global, json!("blue")).await?;
    let variant = flags.resolve_value(
        "purchase-button", FlagScope::User("account-42"), json!({ "color": "green" }),
    ).await?;
    assert_eq!(variant, json!({ "color": "green" }));
    assert!(flags.is_enabled_for_user("purchase-button", "account-42").await?);
    Ok(())
}
```

`value(flag, scope)` checks an exact scoped value, then a stored global
value, then the existing boolean rule for that scope. It returns `None`
when no applicable value or rule exists. It returns `Some(Value::Null)`
for a stored JSON null. The `is_enabled*` checks treat a missing value
and JSON `false` as inactive. JSON null, zero, empty strings, and other
JSON values are active. `is_enabled_for_percentage` also observes the
user and global values. Its boolean-rule fallback still applies only
global enablement and the percentage rollout.

`set_value` replaces one exact scope. `resolve_value` writes a candidate
only if an exact assignment is absent and returns the stored winner to
every concurrent caller. It can assign a new scoped value even when a
global fallback exists. `forget_value` removes one exact override and
reveals the fallback. `get_config`, `set_config`, and `list` continue to
operate on boolean rules independently of the stored values.

`enable` replaces the boolean rule with a globally enabled, untargeted rule.
`disable` clears the global switch and preserves its targeting rules. Both
clear an explicit global JSON value while preserving user and group values.
An exact assignment can still make its own scope active or inactive.
`delete` removes the boolean rule and every stored value for that flag in
the current namespace. Recreating the flag starts with no old assignments.

The SQL stores initialize an additional `rf_feature_values` table alongside
the existing rules table. Existing boolean rows need no backfill. The
constructors require permission to create the additional table on upgrade.
Value upserts and first-writer assignment are atomic. Global switch changes
and flag deletion commit their rule and value changes together. For SQLite,
use version 3.35 or later for `RETURNING`. Custom `FlagStorage`
implementations can continue serving the existing boolean API and must
implement the rich-value methods to opt in. Upgrade all writers before
enabling rich values, because older writers can change or delete boolean
rules independently of stored variants.

See [Laravel 13 Pennant rich values](https://laravel.com/docs/13.x/pennant#rich-feature-values).

## Feature values in Tera views

Choose which flags a view needs in the HTTP handler. Create a fresh snapshot
for the authenticated viewer, then insert it in the Tera context under an
explicit name. RustForge's application middleware can supply the store for
the request. With a standalone router, call `Feature::with_store` around the
request future or use `FeatureFlags::view_snapshot` with an injected store.

```rust,ignore
let view_features = Feature::for_user(verified_user_id)
    .view_snapshot(["purchase-button", "new-checkout"])
    .await?;
let mut context = tera::Context::new();
context.try_insert("view_features", &view_features)?;
let page = templates.render("checkout.html", &context)?;
```

```jinja2
{% set purchase = view_features["purchase-button"] %}
{% if purchase.active and purchase.value.color == "green" %}
<button>{{ purchase.value.label }}</button>
{% endif %}
{% if view_features["new-checkout"].active %}
<a href="/checkout/new">Try checkout</a>
{% endif %}
```

Each requested name has an `active` boolean and a JSON `value`.
Use `active` for Pennant's activation rule, including active zero and JSON
null. Use `present` to distinguish a stored JSON null from an unknown flag.
Names that were not requested are absent. When a name is optional in a
template, check it with Tera's `is defined`.

A failed store read returns an error for the entire snapshot. Map it to an
appropriate HTTP response before rendering. The snapshot has no store or
identity and performs no access at render time. It freezes each resolved
value for this render, with separate reads for distinct flags. Rebuild it
per request. Use a fixed list of flags whose values may be shown to the
viewer, and keep HTML autoescaping enabled. Feature visibility is a view
decision. Authorize the underlying action in its own handler.

This is the explicit-context counterpart to the
[Laravel 13 Pennant template checks](https://laravel.com/docs/13.x/pennant#rich-feature-values).

## Discover feature resolvers

Implement `FeatureResolver`, give it a stable storage name and add
`register_feature!(Dashboard)` in the same application or library. A linked
module can provide definitions without changing a central list. Call
`FeatureFlags::with_storage(storage).discover()?` at boot. Each application
constructs its own registered resolvers. Duplicate definitions fail during
discovery. `define` accepts a resolver built with application dependencies.

The optional `before` method may temporarily override a value. Each user,
group and the global viewer have independent assignments. A first resolution
may race across workers, so keep the resolver free of side effects. The
built-in stores atomically retain the winner. Explicit configuration rules
apply when no assignment exists. `Feature::defined()` lists local definitions.
`Feature::for_user(id).all().await?` also includes configured or assigned
values for that user. `activate_for_everyone` and `deactivate_for_everyone`
update the assignments that already exist. A future viewer still uses the
resolver. Purging removes stored assignments and configuration.

To protect an Axum route, use
`middleware::from_fn(rf::web::require_features(["dashboard"]))` inside
authentication middleware that supplies a verified `rf::web::FeatureSubject`
extension. The guard checks every flag. It returns 401 for an absent subject,
403 for inactive features and 503 for an unavailable store.

See [discovery and persistence tests](tests/discovery.rs),
[HTTP middleware](../../crates/rf/tests/feature_flags_http.rs) and
[Laravel feature discovery](https://laravel.com/php/docs/13.x/pennant#feature-discovery).
