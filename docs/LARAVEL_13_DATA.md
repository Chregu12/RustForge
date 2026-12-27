# Laravel 13 data APIs in RustForge

The table maps selected Laravel behavior to callable Rust APIs and regression
tests. SQLite and a disposable local PostgreSQL 16 instance passed the
rollback, keyset and JSON:API integration suites. The factory and durable
model serialization tests use SQLite. The MongoDB and Redis row refers to
the earlier loopback service verification.

| Laravel 13 behavior | RustForge API | Test path | Boundaries |
| --- | --- | --- | --- |
| [JSON:API resources](https://laravel.com/docs/13.x/eloquent-resources), includes and sparse fieldsets | `rf_api_resources::jsonapi::orm::OrmResource`, `JsonApiRequest`, `paginate_cursor` | [rf-api-resources/tests/jsonapi_orm_http.rs](../extensions/rf-api-resources/tests/jsonapi_orm_http.rs), feature `orm` | Server registers relations, exposed columns and scoped selectors. Clients may only request the configured projection. |
| [Database queries](https://laravel.com/docs/13.x/queries) and [cursor pagination](https://laravel.com/docs/13.x/pagination) | `rf_orm::QueryBuilder::cursor_paginate`, native `DB::table(...).cursor_paginate_by`, `rf_pagination` navigation renderers | [rf-orm/tests/keyset_pagination.rs](../crates/rf-orm/tests/keyset_pagination.rs), [rf-pagination/tests/rendered_navigation.rs](../extensions/rf-pagination/tests/rendered_navigation.rs) | Typed keyset pages use stable primary key order. Native facade pages use a selected unique key. Separate requests have independent snapshots. |
| [Migrations and fresh installs](https://laravel.com/docs/13.x/migrations), [seeding](https://laravel.com/docs/13.x/seeding) | `Migrator::run`, `rollback_batch`, `wipe_migrate_and_seed`, `WipeTarget` | [rf-orm/tests/database_wipe.rs](../crates/rf-orm/tests/database_wipe.rs), [rf-orm/tests/migrations_history.rs](../crates/rf-orm/tests/migrations_history.rs) | Scoped wipe requires explicit target confirmation. `Migrator::fresh` runs tracked down/up operations, retaining unrelated tables. PostgreSQL and SQLite support atomic DDL and seed rollback for the scoped wipe. MySQL DDL may commit implicitly. |
| [Redis](https://laravel.com/docs/13.x/redis) and [MongoDB](https://laravel.com/docs/13.x/mongodb) | `rf_orm::redis_db::RedisDatabase`, `rf_orm::mongo::MongoDatabase`, `rf_eloquent::mongo::MongoRepository` | [rf-orm/tests/nosql_databases.rs](../crates/rf-orm/tests/nosql_databases.rs), features `mongodb,redis`; [rf-eloquent/tests/mongo_models.rs](../crates/rf-eloquent/tests/mongo_models.rs), feature `mongodb` | These are separate backend APIs with native Redis commands and BSON filters. A SQL query builder cannot execute against them. |
| [Eloquent relationships](https://laravel.com/docs/13.x/eloquent-relationships), [collections](https://laravel.com/docs/13.x/eloquent-collections) and [serialization](https://laravel.com/docs/13.x/eloquent-serialization) | `rf_eloquent::EagerLoader`, `ModelCollection`, `ModelReferences`; typed SeaORM relations and scoped projections | [rf-eloquent/tests/model_serialization.rs](../crates/rf-eloquent/tests/model_serialization.rs), [rf-api-resources/tests/jsonapi_orm_http.rs](../extensions/rf-api-resources/tests/jsonapi_orm_http.rs) | Application code registers relationship loaders and serialization metadata. Restoring a durable model reference requires the model hydrator and loader when reopening the application. |
| [API resources](https://laravel.com/docs/13.x/eloquent-resources) and [related factories](https://laravel.com/docs/13.x/eloquent-factories) | `ResourceEntity`, `ToResource` and `ToResourceCollection`, `ResourceBuilder`, `NestedResource`; `SqlFactory::for_parent`, `has_children_with`, `has_attached` | [rf-api-resources/tests/jsonapi_orm_http.rs](../extensions/rf-api-resources/tests/jsonapi_orm_http.rs) and `resource_responses.rs`; [rf-testing/tests/sql_factory.rs](../extensions/rf-testing/tests/sql_factory.rs), feature `orm` | Default resource selection follows the compiled SeaORM entity association. Each application supplies the resource mapping and chooses exposed fields. Conditional counts require a projected count. Loaded empty collections and loaded null values stay distinct from unloaded relations. SQL factories require typed entities and explicit relation definitions. |

Database cases with `#[ignore]` require an explicit opt-in and their fixtures. The MongoDB and
Redis transport tests use the fixture setup in the [ORM guide](../crates/rf-orm/README.md).

## Laravel 13 query and model upgrade contracts

Facade `upsert` requires a nonempty conflict key list. MySQL and MariaDB
still choose conflicts using database indexes. `DeleteBuilder::where_related`
keeps predicates and values separate, and `order_by` with `limit` chooses
a bounded target set with primary-key tie-breaking. MySQL uses a single-target
delete with a correlated predicate. PostgreSQL and SQLite bound the set
using a subquery. The [joined delete test](../crates/rf-orm/tests/joined_delete.rs)
checks duplicate related rows, ordering, tenant isolation and rollback.

Rust models use explicit construction and pivot-table names. The PHP boot
hook and pluralization changes therefore have no corresponding lifecycle or
inference switch. `ModelReferences::restore` reloads authorized eager relations
for a persisted collection, and `ScopedCondition` carries named scope exclusions
through nested predicates. [Laravel 13 upgrade guide](https://laravel.com/docs/13.x/upgrade)

### Timestamp types

Use `time::OffsetDateTime` for SeaORM timestamp-with-offset columns, soft
deletes, migration timestamps and model scope thresholds. Use
`time::PrimitiveDateTime` for offset-free SQL timestamps. Attribute casts
and model events use `jiff::Timestamp`, and validation uses the Jiff civil
calendar. The database facade continues to serialize dates and time strings
with the existing SQL and RFC 3339 shapes.

### Native MySQL and MariaDB tests

Enable `rf-orm/mysql`, `rf-eloquent/mysql` or `rf/mysql` on the package
you use. Each enables the native facade and SeaORM MySQL drivers. The
PostgreSQL-only profile keeps these drivers out of the application graph.
The native test runner enables the feature for you.

Run the integration tests from the workspace root with a local engine
distribution and cached Rust dependencies.

```bash
bash scripts/test-mysql-engines.sh mysql /path/to/mysql
bash scripts/test-mysql-engines.sh mariadb /path/to/mariadb
```

The runner initializes its own database, disables TCP and uses a private
Unix socket. It exercises ordered, limited deletes with related predicates,
keyset pagination, scoped queries, upsert, migration history and schema DDL,
foreign-key-aware wipe, transactions and savepoints. It exercises MySQL's
external-view dependency guard on both engines. When the engine lacks
`VIEW_TABLE_USAGE`, view deletion fails before any schema changes. It also
runs MariaDB-specific facade checks.
The suites passed with MySQL Community 8.4.13 and MariaDB 11.8.10 on macOS
ARM64. Both passed the schema and migration history cases, including errors
after DDL. MySQL-compatible DDL can implicitly commit.
MySQL exposes a native JSON type. MariaDB's JSON functions expose text,
which callers can deserialize explicitly. The runner expects a distribution
that already works from the supplied path and removes its database on exit.

## SQL Server

Enable `rf-orm/sqlserver` for the native `DB` and `ModelFacade` paths.
`DB::sqlserver_columns(schema, table)` inspects a user table on the active
writer. It returns column names, types, maximum lengths in bytes, precision,
scale, flags and default definitions in catalog order. Metadata follows the
login's visibility rules. The query binds the schema and table names as data.
The SQL Server APIs run on the native driver. SeaORM-backed APIs continue
to use their supported database backends. [Laravel database connections](https://laravel.com/docs/13.x/database)
[Laravel migrations](https://laravel.com/docs/13.x/migrations)

`python3 scripts/test-sqlserver.py` runs the dialect and [TDS loopback test](../crates/rf-orm/tests/sqlserver_tls.rs).
These cover placeholder translation, paging and merge grammar, exact numeric
and binary values, connection options and the first TDS PRELOGIN packet.
The loopback peer verifies TLS 1.3 with pure `MLKEM768` and rejects classical
and hybrid peers, hostname mismatches and an unrelated CA. A separate scripted
exchange accepts PRELOGIN and LOGIN7 and verifies bound CRUD requests on the
encrypted stream. Its synthetic replies exercise exact BIGINT and BIT row
decoding, generated identity and affected row counts. It also checks the
BEGIN, SAVE, ROLLBACK TO SAVEPOINT and COMMIT SQL batches. SQL execution and
storage semantics require the separate engine test. TDS 8 transport is
negotiated by ALPN. The transcript uses an 8.0 `LOGIN7` and checks replies
carrying both `0x08000000` and `0x74000004` in `LOGINACK`.
[MS-TDS capability negotiation](https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-tds/6809de85-1665-44ad-a459-6f6621e02257)
[Microsoft JDBC protocol constants](https://github.com/microsoft/mssql-jdbc/blob/main/src/main/java/com/microsoft/sqlserver/jdbc/IOBuffer.java)

The workspace pins [Tiberius 0.13.0](https://github.com/tiberius-rs/tiberius/releases/tag/v0.13.0)
with the [TDS patch](../vendor/db-tls-patches/tiberius.patch). It advertises the
8.0 login field in strict mode and interprets 8.0 as a modern feature level
when decoding responses. The patch leaves TLS and certificate validation in
the existing transport. `python3 scripts/check-db-tls-vendor.py` verifies
the archive pin and overlay. The vendor directory retains the upstream MIT
and Apache 2.0 licenses.

For an existing disposable database, set `RF_ORM_TEST_SQLSERVER_CONNECTION`
to the ADO connection string and run `python3 scripts/test-sqlserver.py --engine`.
An example string is `Server=tcp:sql.test,1433;Database=rf_fixture;User ID=rf_fixture;Password=<secret>;TrustServerCertificateCA=/path/to/ca.pem`.
Use the certificate's DNS name and protect the environment variable. The
driver enforces strict TDS 8 with certificate verification and TLS 1.3 pure
`MLKEM768`. The server must independently support that group. Microsoft's
TDS 8 and TLS 1.3 version support alone cannot establish that capability.
[Microsoft SQL Server TLS 1.3 support](https://learn.microsoft.com/en-us/sql/relational-databases/security/networking/tls-1-3?view=sql-server-ver17)

The [engine test](../crates/rf-orm/tests/sqlserver_facade.rs) requires a login
with permission to create and drop its own schema and tables in the disposable
database. It covers native DDL rollback, model facade CRUD, schema inspection,
pagination, savepoints, native date/time conversion and scoped wipe. The
runner uses an existing engine.
No compatible local engine was available for this parity check, so the test
was compiled and engine behavior remains unverified.

### Native migration history

`rf_orm::sqlserver::SqlServerMigrator` accepts a confirmed database name, an
existing application-owned schema, a history-table name and the ordered plan.
Each `SqlServerMigration` declares an ID and separate lists of trusted T-SQL
statements for `up` and `down`. `migrate` commits all pending statements and
their history together. Reopening the connection can recover the same history.
`rollback_last_batch` runs the latest batch in reverse order, with history
changes in the same transaction. An exclusive SQL Server application lock
serializes history operations across clients in the same database. The
history stores the exact definitions and rejects reordered, removed or edited
applied migrations. The history table initializes on the first operation.
Keep credentials and private data out of migration statements stored there.

Use transactional DDL and keep schema changes under the migrator's transaction.
Supply separate statements for client-side `GO` batches. `migrate`, `history`
and `rollback_last_batch` own their transaction and require calls outside an
active facade transaction. `SqlServerMigrationError::Transaction` retains
the failure phase. If a commit acknowledgment is lost, reconnect and inspect
history before deciding whether to rerun a migration.

### Typed models

Enable `rf-eloquent/sqlserver` and implement `SqlServerModel` for a Serde row
type. Declare the schema, table, one unique primary key, and the projected
columns. `SqlServerRepository` returns typed rows for create, find, update
and delete. It binds scalar values and accepts only declared write columns.
With `rf/sqlserver`, use `rf::eloquent_sqlserver` for these types and
`rf::sqlserver` for migration types.
The caller can supply a serializable write struct with the matching field
names, or a JSON object. `has_one`, `has_many`, `belongs_to` and
`belongs_to_many` load related models through declared columns and pivot
tables. `in_schema` lets the caller pick an authorized schema. Database
permissions still govern access to rows and schemas.

Repository calls use the active facade writer and join an enclosing
`DB::transaction` or `DB::savepoint`. The native writes use `OUTPUT` to return
database defaults and generated keys. SQL Server requires the target table
to have no enabled trigger for the write action when using direct `OUTPUT`.
A result-decoding error outside a transaction can
follow an already committed write. Composite primary keys and SeaORM model
derives are outside this native API. [SQL Server OUTPUT clause](https://learn.microsoft.com/en-us/sql/t-sql/queries/output-clause-transact-sql?view=sql-server-ver17)

The opt-in runner also includes the [typed engine journey](../crates/rf-eloquent/tests/sqlserver_models.rs).
It exercises discarded migration batches, stored history, rollback order,
typed CRUD and relationships, constraint errors and savepoint rollback.
The offline suites verify history invariants, identifier quoting and the
write-attribute contract independently of an engine.

For the PostgreSQL regressions, set `RF_ORM_TEST_PG_URL` and
`RF_ORM_MIGRATIONS_TEST_PG_URL` to the URL of a disposable PostgreSQL fixture.
Run these commands from the workspace root.

```bash
cargo test --locked -p rf-orm --test database_wipe --test keyset_pagination --test migrations_history -- --include-ignored --skip mysql
cargo test --locked -p rf-api-resources --features orm --lib --test jsonapi_orm_http --test resource_responses -- --include-ignored
cargo test --locked -p rf-eloquent --test model_serialization
cargo test --locked -p rf-pagination --test rendered_navigation
cargo test --locked -p rf-testing --features orm --test sql_factory
```

## MongoDB document models

The opt-in `mongodb` feature on `rf-eloquent` adds
`MongoEntity` and `MongoRepository` on top of the native BSON driver in
`rf-orm`. Model-owned predicates scope queries, updates, replacements,
deletes and relationship lookups. Validate new documents in `before_write`
when an insert must enforce tenant or visibility rules. Relationship helpers cover has-one, has-many,
belongs-to and arrays of referenced IDs. Multiple parents can be included
in one related query. `load_nested` assembles a typed two-level has-many
graph using batched queries and each related model's scope. Polymorphic
lookups take explicit BSON type fields and application-owned discriminators.
Applications using the `rf` facade can enable its `mongodb` feature and
import `rf::mongo` or `rf::eloquent_mongo`.

Use `MongoQuery::and_where` to compose predicates and `paginate` for
numbered pages with a stable identity tie-breaker. Use
`MongoRepository::cursor_page` for forward traversal ordered by BSON identity.
Use a single BSON identity type in each paginated collection. The count and page query
are separate reads. Native model collections support batch inserts, and
filtered queries support bulk updates, deletes and atomic upserts. A model's
single-document repository operations run validation hooks and notify
successful writes. Bulk operations skip model hooks. Use the native driver
session for explicit transactions on a replica set. An in-session create
runs validation and leaves commit notifications to the caller.

`rf-eloquent/tests/mongo_models.rs` exercises the opt-in API. Set
`RF_ELOQUENT_MONGO_URL` to a disposable replica-set fixture on loopback,
using the verified pure ML-KEM transport. Run from the workspace root.
The relationship, cursor and transaction checks passed against a disposable
MongoDB Community 8.0.40 replica set running natively on macOS ARM64 with
the loopback TLS fixture described in the [ORM guide](../crates/rf-orm/README.md).
For a reproducible run, use `python3 scripts/test-mongo-models.py` with
MongoDB 8 on `PATH`, or pass `--mongod /path/to/mongod`. The runner builds
the Rust tests offline against the locked dependencies, starts both fixture
processes on loopback and removes the temporary database on exit. Use
`directConnection=true` for a manually provisioned single fixture seed
behind that test peer.

```bash
cargo test --locked -p rf-eloquent --features mongodb --test mongo_models -- --ignored
```

Embedded fields use typed BSON serialization. Declare BSON identity fields
with `#[serde(rename = "_id")]`. For generated identities the driver returns
the inserted value. Applications choose which polymorphic branch to load. Cursor pages use
ascending identity order. Nested loading supports the two declared levels.
[Laravel MongoDB feature guide](https://www.mongodb.com/docs/drivers/php/laravel-mongodb/current/feature-compatibility/)


### PostgreSQL vector search

A native PostgreSQL 16 fixture also verified that abandoned facade and
direct-manager transactions release row locks. The regression reuses the
affected keys from an independent session. The fixture also verified paging,
fresh column metadata after schema changes, and concurrent migration history.

A native PostgreSQL 16 fixture with pgvector 0.8.1 passed scoped semantic
search, cosine ordering across facade pages, and ANN index lifecycle tests.
PostgreSQL accepted connections over a private Unix socket. The embedding
and reranking fixtures listen on loopback and return synthetic data.

Set `RF_SEARCH_TEST_POSTGRES_URL` to a disposable PostgreSQL database with
pgvector installed. Use a loopback host in the URL and `host=/path/to/socket`
to select a private socket. The data driver recognizes explicit
`sslmode=disable` for this local fixture.

```bash
cargo test --locked -p rf-search --features semantic-orm --test vector_facade --test semantic_index --test semantic_postgres -- --include-ignored
```
