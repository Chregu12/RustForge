# rf-seeder

Register named seeders and select individual seeders or run all of them.
Dependencies run before their dependents, and a run validates missing
dependencies and cycles before calling any seeder.

`ContextSeeders` passes the same caller-owned context to every seeder. Use it
with `rf_orm::migrations::SchemaContext` to run seeders on the transaction
provided by a migration or a confirmed database wipe.

```rust,ignore
use rf_orm::{MigrationError, WipeTarget};

migrator.wipe_migrate_and_seed(WipeTarget::SqliteMemory, async |schema| {
    seeders.run_all(schema).await
        .map_err(|error| MigrationError::InvalidState(error.to_string()))?;
    Ok(())
}).await?;
```

Each context-based run evaluates dependencies once. The caller controls
transaction completion, so a retry after rollback starts a new run.

```bash
cargo test --locked -p rf-seeder --test seed_plan
```

The database wipe test in [rf-orm](../../crates/rf-orm/README.md#confirmed-schema-wipe-and-seed)
also verifies that a seeder error rolls back SQLite and PostgreSQL schema changes.
