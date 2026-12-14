# Database persistence

The [reference API](../../examples/reference-app/README.md#database-and-probes)
shows persistent SQLite and PostgreSQL configuration for authenticated HTTP
requests. Set `DATABASE_URL` to a SQLite file or a PostgreSQL URL supported by
the selected build. When using an SQLite-enabled profile for local development,
leaving the URL unset selects an in-memory database. The reference API creates
its schema at startup and refuses production configuration that uses an
in-memory database.

## Schema changes

See the [ORM migration runner](../../crates/rf-orm/src/migrations.rs) for
running registered migrations and tracking which ones have run. Its
[atomicity tests](../../crates/rf-orm/tests/migration_atomicity.rs) exercise
rollback and serialization against SQLite and an opt-in test PostgreSQL
database. Review the [reference app's concurrency and recovery guide](../../examples/reference-app/README.md#concurrency-and-recovery)
when planning data migrations or driver upgrades.

## Authentication and OAuth

The reference API owns its [user and post schema](../../examples/reference-app/src/main.rs).
Applications integrating the separate OAuth extension should follow the
[Passport extension documentation](../../extensions/rf-passport/README.md)
and review its [client repository](../../extensions/rf-passport/src/client/repository.rs)
and [token repository](../../extensions/rf-passport/src/token/repository.rs)
when choosing persistence for their OAuth data.
