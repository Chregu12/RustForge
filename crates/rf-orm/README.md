# rf-orm: Laravel-Inspired Type-Safe Database ORM

A powerful, Laravel-Eloquent-inspired ORM built on top of SeaORM, providing a familiar and ergonomic API for Rust developers.

## Features

### Core Features
- ✅ Laravel-style Query Builder API
- ✅ Eloquent-style relationships (BelongsTo, HasMany, BelongsToMany)
- ✅ Model events (creating, created, updating, updated, etc.)
- ✅ Transaction support with automatic rollback
- ✅ Eager loading to prevent N+1 queries
- ✅ Connection pooling and management
- ✅ Soft delete trait
- ✅ Migration support
- ✅ Testing utilities
- ✅ Scopes for reusable query logic
- ✅ Collection helpers

### Advanced Features (Phase 2)
- ✅ **HasOneThrough & HasManyThrough** - Access distant relationships
- ✅ **MorphToMany** - Polymorphic many-to-many relationships
- ✅ **Subquery Support** - Complex filtering with nested queries
- ✅ **Advanced Aggregations** - withCount, withSum, withAvg, etc.
- ✅ **Loading Control** - Lazy, eager, and lazy-eager loading strategies

## Database facade

Call `DB::connection` once during startup. It selects a process-wide backend.
Use a SQLite file path or `:memory:`, or a PostgreSQL or MySQL URL. Opening a
new connection can fail. Propagate the error before accepting requests.
Use `DB::driver_name()` in diagnostics. The legacy default connection
name can contain its source URL and credentials. Keep it out of logs.

### Named pools and read replicas

Register pools at startup. Each `DB::using` callback selects a connection for
the current task. New Tokio tasks choose a connection independently.
Use `DB::using_sync` for synchronous operations. A builder created inside
the scope cannot execute against another pool, even if the name has been
reused. `DB::unregister_connection` removes the name for future callers and
lets existing scopes finish on their original pool.

```rust
use rf_orm::DB;

async fn example(primary: &str, reader: &str) -> Result<usize, String> {
    DB::register_read_write("sales", primary, reader, true)?;
    DB::using("sales", || async {
        DB::transaction(|| async {
            DB::table("orders").where_eq("id", 7).increment("visits", 1).await?;
            Ok(())
        }).await?;
        DB::table("orders").count().await
    }).await
}
```

For a single pool use `DB::register_connection("sales", primary)?`. Use a
native SQLite filename, `:memory:`, a PostgreSQL URL or a MySQL URL.
Configure the reader with a read-only account on the same driver. The
application supplies a replicated database. RustForge routes queries and
does not synchronize the servers.

Raw `select` and ordinary builder reads use the reader. Writes, transactions
and queries that find a row before updating or creating it use the primary.
Pass `true` as the last argument of `register_read_write` to keep reads on
the primary after a successful write in this scope. A rolled-back transaction
does not change routing. To request fresh data explicitly, use
`DB::select_from_write_connection` or `DB::table("orders").use_write_connection()`.
Select a pool before opening a transaction. Pool changes inside a transaction
are rejected. See [routing and cancellation tests](tests/named_connections.rs).

### Scoped writes

`first_or_create`, `update_or_create` and `update_or_insert` require a
nonempty object of search attributes. They combine these values with
the existing predicate as a group and include the search values on insert.
`update_or_create` needs an `id` on an existing row. Use
`try_first_or_new` when the caller must distinguish query errors from an
unsaved object. Add unique constraints covering the complete identity,
including the tenant key. `create_or_first` attempts the insert before
reading. If a concurrent insert wins, the helpers recognize the driver's
unique-key error and look up the matching row on the primary with all
original predicates. Other errors propagate. Inside `DB::transaction` the
insert runs in a savepoint so a PostgreSQL constraint error can be recovered.
If isolation prevents seeing the other transaction's commit or no row
matches the scope, the helper returns the error. For a single atomic
write, use the database-native `upsert` operation.

Use `create_or_first_with_status` on a builder or model when only the
winning caller should schedule work. Match `Creation::Inserted(row)` and
`Creation::Existing(row)`, or call `was_recently_created()` before
`into_row()`. The insertion still belongs to the surrounding transaction.
The [reference app](../../examples/reference-app/src/main.rs) uses this
result to reject a duplicate registration without sending a second email.

### Transactions

```rust
use rf_orm::DB;
use serde_json::json;

async fn record_visit(user_id: i64) -> Result<(), String> {
    DB::transaction(|| async {
        let updated = DB::table("users").where_eq("id", user_id)
            .increment("visits", 1).await?;
        if updated != 1 {
            return Err("missing user".into());
        }
        DB::table("visits").insert(json!({"user_id": user_id})).await?;
        Ok(())
    }).await
}
```

`DB::transaction` keeps one connection across yields and rolls back on
errors, cancellation or unwinding. A spawned task has a separate scope.
Use `DB::savepoint` for nested work on the same connection. The facade
rejects a second `DB::transaction` or a manual commit inside that scope.
Use the manual begin/commit/rollback API only on one synchronous thread.
The facade blocks while a statement executes. Use the asynchronous
SeaORM APIs for workloads that require nonblocking database I/O.

```rust
use rf_orm::DB;
use serde_json::json;

async fn import(names: &[String]) -> Result<Vec<usize>, String> {
    DB::transaction(|| async {
        let mut rejected = Vec::new();
        for (index, name) in names.iter().enumerate() {
            let result = DB::savepoint(|| async {
                DB::table("contacts").insert(json!({"name":name})).await?;
                Ok(())
            }).await;
            if result.is_err() {
                rejected.push(index);
            }
        }
        Ok(rejected)
    }).await
}
```

Each failed item rolls back to its own savepoint. The outer transaction
controls the final commit of all accepted items. `DB::transaction_level()`
returns zero outside a transaction and one plus the savepoint depth inside.
Await one savepoint at a time. Sibling futures cannot use the same session
while one is pending. Cancelling a unit inside its parent rolls back the
unit. If cleanup fails, the outer transaction cannot commit. Avoid DDL that
implicitly commits on MySQL. See the [cancellation tests](tests/savepoints.rs).

Use `DB::after_commit(move || ...)` to run a synchronous listener after
the outer transaction commits. Listeners run in registration order and
can read the committed data on the same named connection. A rollback,
cancellation or failed commit drops the callbacks registered in that unit.
Outside a transaction the listener runs immediately. A listener panic
propagates after the other callbacks run. The write remains committed.
See the [callback tests](tests/after_commit.rs) and
[post-commit job dispatch](../rf-queue/README.md#dispatch-after-a-database-commit).

PostgreSQL can answer a commit with a rollback after an application
swallows a statement error. The facade checks that the transaction can
still create a savepoint before it commits. MySQL verifies that the original
transaction's savepoint still exists. Always propagate database errors or
handle them inside a savepoint. Avoid manual transaction control in raw SQL.

Choose identifiers, sort directions, comparison operators and raw SQL from
trusted application code. Bind request data separately. For PostgreSQL, use
`??` for the bare JSON existence operator in parameterized statements.
`to_sql()` displays the template. `build_sql()` also returns the bound values.
Keep the latter out of logs. Group predicates with `where_nested` and
`or_where_nested`. AND and OR otherwise follow SQL precedence in call order.

Batch inserts and upserts use a single statement and require matching columns.
Upserts need a nonempty conflict key. MySQL uses the table's actual unique
indexes. PostgreSQL inserts expect a non-negative integer `id` column.
Exact decimal values are returned as strings. Only MySQL supports ordered
or limited writes here. Grouped and offset writes return an error.
The [three-driver integration suite](tests/facade_sql.rs) checks these
contracts. The [release guide](../../docs/RELEASE_VERIFICATION.md) lists
the commands and database prerequisites.

## Quick Start

Add to your `Cargo.toml`:

```toml
[dependencies]
rf-orm = "0.1"
sea-orm = "1.2"
tokio = { version = "1", features = ["full"] }
```

### Basic Usage

```rust
use rf_orm::prelude::*;
use sea_orm::entity::prelude::*;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Connect to database
    let db = DatabaseManager::connect(DatabaseConfig {
        url: "sqlite::memory:".to_string(),
        ..Default::default()
    }).await?;

    // Laravel-style query
    let posts = Post::query(db.connection().clone())
        .where_eq(post::Column::Published, true)
        .where_gt(post::Column::Views, 100)
        .order_by_desc(post::Column::CreatedAt)
        .limit(10)
        .get()
        .await?;

    // Relationships
    for post in &posts {
        let author = post.load_belongs_to::<User>(db.connection()).await?;
        let comments = post.load_has_many::<Comment>(db.connection()).await?;
    }

    Ok(())
}
```

## Documentation

### Guides
- [SQLite, PostgreSQL and MySQL examples](tests/facade_sql.rs) cover queries, writes and transaction boundaries.
- [Relationships](src/relationships) covers model associations and eager loading.

### Feature Documentation

#### Query Builder

```rust
// Simple queries
let users = User::query(db)
    .where_eq("active", true)
    .where_like("name", "%John%")
    .order_by("created_at", "desc")
    .limit(10)
    .get()
    .await?;

// Subqueries
let users_with_posts = User::query(db.clone())
    .where_in_subquery(
        "id",
        Subquery::new::<post::Entity>(db.clone())
            .select("user_id")
            .where_eq("published", true)
    )
    .get()
    .await?;

// Chunking for large datasets
Post::query(db)
    .chunk(100, |posts| async {
        for post in posts {
            process_post(post).await?;
        }
        Ok(())
    })
    .await?;
```

#### Basic Relationships

```rust
// BelongsTo
let author = post.load_belongs_to::<User>(&db).await?;

// HasMany
let posts = user.load_has_many::<Post>(&db).await?;

// BelongsToMany
let tags = post.load_many_to_many::<Tag>(&db).await?;
```

#### Advanced Relationships

```rust
// HasManyThrough: Country -> User -> Post
use rf_orm::relationships::through::*;

let posts = has_many_through::<post::Entity, user::Entity>(
    &db,
    country.id,
    "country_id",
    "user_id",
).await?;

// MorphToMany: Polymorphic tags
use rf_orm::relationships::morph_to_many::*;

// Attach a tag to a post
attach_morph(&db, "Post", post.id, "taggables", "taggable", "tag_id", tag.id).await?;

// Load all tags
let tags = morph_to_many::<tag::Entity>(&db, "Post", post.id, "taggables", "taggable").await?;

// Sync tags (replace all)
sync_morph(&db, "Post", post.id, "taggables", "taggable", "tag_id", &[1, 2, 3]).await?;
```

#### Aggregations

```rust
use rf_orm::query::aggregations::*;

// Count related records
let post_count = load_count(&db, "posts", "user_id", user.id).await?;

// Sum values
let total_views = load_sum(&db, "posts", "views", "user_id", user.id).await?;

// Average
let avg_rating = load_avg(&db, "posts", "rating", "user_id", user.id).await?;

// Min/Max
let min_price = load_min(&db, "products", "price", "category_id", category.id).await?;
let max_price = load_max(&db, "products", "price", "category_id", category.id).await?;
```

#### Loading Strategies

```rust
use rf_orm::relationships::loading::*;

// Lazy loading (on-demand)
let posts = user.lazy_load::<post::Entity>(&db).await?;

// Eager loading (prevent N+1)
let users = User::query(db.clone()).get().await?;
let with_posts = eager_load::<user::Entity, post::Entity>(users, &db).await?;

// Lazy eager loading (load for collection after fetching)
let mut users = User::query(db.clone()).get().await?;
users.load::<post::Entity>(&db, "posts").await?;
```

#### Model Events

```rust
use rf_orm::prelude::*;
use async_trait::async_trait;

#[async_trait]
impl ModelEvents for post::ActiveModel {
    async fn before_create(&mut self) -> EventResult {
        // Auto-generate slug
        self.slug = Set(slugify(&self.title));
        Ok(())
    }

    async fn after_create(&self) -> EventResult {
        // Send notification
        notify_new_post(self).await?;
        Ok(())
    }

    async fn before_update(&mut self) -> EventResult {
        // Update timestamp
        self.updated_at = Set(chrono::Utc::now().naive_utc());
        Ok(())
    }
}
```

#### Transactions

```rust
use rf_orm::prelude::*;

db.connection().transaction(|tx| async move {
    // Create user
    let user = User::create(tx, user_data).await?;

    // Create profile
    let profile = Profile::create(tx, profile_data).await?;

    // Both operations succeed or both rollback
    Ok(())
}).await?;

// With savepoints
let mut tx = db.connection().begin().await?;

let sp = tx.savepoint("before_update").await?;

match risky_operation(&tx).await {
    Ok(_) => sp.commit().await?,
    Err(_) => sp.rollback().await?,
}

tx.commit().await?;
```

#### Scopes

```rust
use rf_orm::scopes::*;

// Define reusable scopes
fn published() -> ScopeFn {
    Box::new(|query| {
        query.where_eq("published", true)
    })
}

fn popular() -> ScopeFn {
    Box::new(|query| {
        query.where_gt("views", 1000)
    })
}

// Use scopes
let posts = Post::query(db)
    .apply_scope(published())
    .apply_scope(popular())
    .get()
    .await?;
```

#### Collections

```rust
use rf_orm::collection::*;

let users = User::query(db).get().await?.into_collection();

// Filter
let active = users.filter(|u| u.active);

// Map
let names: Vec<String> = users.map(|u| u.name.clone()).collect();

// Chunk
for chunk in users.chunk(10) {
    process_batch(chunk).await?;
}

// Pluck
let ids: Vec<i64> = users.pluck(|u| u.id);

// Group by
let by_country = users.group_by(|u| u.country_id);
```

#### Soft Deletes

```rust
use rf_orm::soft_delete::*;

// Soft delete a model
post.soft_delete(&db).await?;

// Query excluding soft-deleted
let active_posts = Post::query(db).get().await?;

// Include soft-deleted
let all_posts = Post::query(db).with_trashed().get().await?;

// Only soft-deleted
let deleted_posts = Post::query(db).only_trashed().get().await?;

// Restore
post.restore(&db).await?;

// Force delete (permanent)
post.force_delete(&db).await?;
```

## Laravel Parity

### Basic Features
| Feature | Laravel | RustForge | Status |
|---------|---------|-----------|--------|
| Query Builder | `User::where('active', true)` | `User::query(db).where_eq("active", true)` | ✅ |
| Relationships | `$user->posts()` | `user.load_has_many::<Post>()` | ✅ |
| Eager Loading | `User::with('posts')` | `eager_load::<user::Entity, post::Entity>()` | ✅ |
| Soft Deletes | `$model->delete()` | `model.soft_delete()` | ✅ |
| Scopes | `User::active()` | `User::query().apply_scope(active())` | ✅ |
| Events | `creating`, `created`, etc. | `before_create`, `after_create`, etc. | ✅ |
| Transactions | `DB::transaction()` | `db.transaction()` | ✅ |

### Advanced Features
| Feature | Laravel | RustForge | Status |
|---------|---------|-----------|--------|
| HasManyThrough | `$country->posts()` | `has_many_through()` | ✅ |
| MorphToMany | `$post->tags()` | `morph_to_many()` | ✅ |
| Subqueries | `whereIn('id', $subquery)` | `.where_in_subquery()` | ✅ |
| withCount | `User::withCount('posts')` | `load_count()` | ✅ |
| withSum | `User::withSum('posts', 'views')` | `load_sum()` | ✅ |
| Lazy Eager Loading | `$users->load('posts')` | `.load::<post::Entity>()` | ✅ |

## Architecture

```
rf-orm/
├── src/
│   ├── collection.rs          # Collection helpers
│   ├── config.rs              # Database configuration
│   ├── error.rs               # Error types
│   ├── events.rs              # Model events
│   ├── manager.rs             # Connection management
│   ├── migrations.rs          # Migration support
│   ├── model.rs               # Base model trait
│   ├── polymorphic.rs         # Polymorphic relations (MorphOne, MorphMany)
│   ├── query_builder.rs       # Laravel-style query builder
│   ├── query/
│   │   ├── aggregations.rs    # Advanced aggregations
│   │   └── subquery.rs        # Subquery support
│   ├── relationships/
│   │   ├── basic.rs           # BelongsTo, HasMany, etc.
│   │   ├── through.rs         # HasOneThrough, HasManyThrough
│   │   ├── morph_to_many.rs   # Polymorphic many-to-many
│   │   └── loading.rs         # Eager/lazy loading control
│   ├── scopes.rs              # Query scopes
│   ├── schema_builder.rs      # Schema building
│   ├── soft_delete.rs         # Soft delete trait
│   └── transaction.rs         # Transaction support
└── tests/
    └── advanced_relationships_test.rs  # Integration tests
```

## Testing

```rust
use rf_orm::testing::*;

#[tokio::test]
async fn test_user_creation() {
    let db = setup_test_db().await;

    let user = create_user(&db, "John Doe").await.unwrap();

    assert_eq!(user.name, "John Doe");
}
```

## Performance Considerations

1. **Use Eager Loading**: Prevent N+1 queries by loading relationships upfront
2. **Use Aggregations**: Count/sum in the database instead of loading all records
3. **Use Subqueries**: Filter complex conditions in a single query
4. **Use Chunking**: Process large datasets without loading everything into memory
5. **Use Transactions**: Group related operations for consistency and performance

## Contributing

Contributions are welcome! Please see the main RustForge contributing guide.

## License

This project is part of the RustForge framework.

## Related Crates

- `rf-database` - Database connection and migration management
- `rf-mail` - Email functionality
- `rf-validation` - Form validation
- `rf-testing` - Testing utilities

## Resources

- [SeaORM Documentation](https://www.sea-ql.org/SeaORM/)
- [Laravel Eloquent Documentation](https://laravel.com/docs/eloquent)
- [RustForge Main Repository](https://github.com/yourusername/rust-dx-framework)


## Scoped joined deletes

Start a typed delete with an equality condition on the target. Match related
rows using typed column pairs and a SeaORM condition. Include tenant columns
when the identifiers are tenant-local.

```rust,ignore
use rf_orm::Model as _;
use rf_orm::sea_orm::{ColumnTrait, Condition};

let deleted = item::Entity::delete_where(item::Column::TenantId, authenticated_tenant)
    .where_related::<tombstone::Entity>(
        [
            (item::Column::TenantId, tombstone::Column::TenantId),
            (item::Column::Id, tombstone::Column::ItemId),
        ],
        Condition::all().add(tombstone::Column::Reason.eq("expired")),
    )?
    .limit(100)
    .exec(&transaction)
    .await?;
```

`where_not_related` matches rows with no qualifying related row. Both
methods target one table and use one bound statement on the given connection
or transaction. A limit counts target rows in ascending primary-key order.
Each target counts once even if several related rows match it. The target's
declared primary key must uniquely identify non-null rows. Self-joins and
arbitrary join projections are outside this API.

This is a physical bulk delete. Database foreign keys and triggers still
apply. Per-model events and soft-delete behavior belong to model operations.
Laravel 13 also warns that ignoring the order or limit of a joined delete
can turn it into an unbounded write.
[Laravel 13 upgrade guide](https://laravel.com/docs/13.x/upgrade#mysql-delete-queries-with-join-order-by-and-limit)

## Migration history and rollback

Register migrations in order on `Migrator` and run `run().await`. Inspect
both the returned `Result` and `BatchResult::is_successful()`. Failed callbacks
are reported in the batch. SQLite and PostgreSQL protect schema changes
and the corresponding history entry in a transaction. Rollback and retry
behavior is exercised in [migration tests](tests/migrations_history.rs).

- `rollback(None)` chooses the latest existing batch. `rollback(Some(n))`
  chooses up to `n` existing batches in descending order, even after gaps.
- `rollback_batch(id)` chooses one specific batch.
- `fresh()` runs the registered down migrations and applies them again.
  It follows a refresh workflow and leaves unrelated tables intact.
- MySQL can commit DDL independently of the migration callback. A failed
  batch can leave schema changes without a matching history entry. Inspect
  the schema before retrying and keep a tested backup. The
  [MySQL tests](tests/migrations_mysql.rs) cover reopen, timestamps and
  partial DDL failure.

## Read replicas and failover

Register a writer and one or more replica URLs for the same SQL driver. Each
outer scope starts with a different replica. Connection acquisition can fall
through to other replicas and, with `ReplicaFallback::Primary`, to the
writer. The facade returns statement failures without replaying SQL. Transactions
use the writer, and sticky scopes read from the writer after a successful write
or commit.

```rust,ignore
use rf_orm::{DB, ReplicaFallback};

DB::register_read_replicas("reporting", writer_url, &replica_urls, true, ReplicaFallback::Primary)?;
let rows = DB::using("reporting", || async {
    DB::table("reports").order_by_asc("id").get().await
}).await?;
```

Use read-only database accounts for replicas and configure replication and
writer promotion on the database side.

## Confirmed schema wipe and seed

`Migrator::wipe_and_migrate` validates an explicit `WipeTarget`, removes
untracked user tables along with the migration ledger, and applies registered
migrations from an empty ledger. `wipe_migrate_and_seed` runs the supplied
seeder against the same migration connection after the new schema is ready.

```rust,ignore
use rf_orm::{MigrationError, WipeTarget};
use sea_orm::ConnectionTrait;

migrator.wipe_migrate_and_seed(WipeTarget::PostgresSchema("app_test"), async |schema| {
    schema.connection().execute_unprepared("INSERT INTO roles (name) VALUES ('member')").await?;
    Ok::<_, MigrationError>(())
}).await?;
```

Choose `SqliteMemory`, `SqliteFile(&path)`, `PostgresSchema(name)`, or
`MySqlDatabase(name)` for the intended target. SQLite restricts the wipe to its
main database. PostgreSQL restricts table removal to the current schema and
lets dependencies outside the table set block the operation. MySQL preflights
external foreign keys. MySQL DDL commits independently, so run the wipe with
other schema writers stopped and inspect the target after a failure.

## SQL Server facade

Enable `rf-orm/sqlserver` to use SQL Server with the native `DB` facade and
`DB::table` builder. Register `sqlserver:` followed by a Tiberius ADO
connection string, such as `Server=tcp:db.example.org,1433;Database=app;Encrypt=Strict`
plus your authentication settings. The facade enforces
[TDS 8.0 strict mode](https://learn.microsoft.com/en-us/sql/relational-databases/security/networking/tds-8-and-tls-1-3)
and certificate validation even when the connection string requests weaker
settings. The endpoint must accept TLS 1.3 and pure ML-KEM-768 before the
first TDS packet. Run the [transport check](tests/sqlserver_tls.rs) with
`cargo test --locked -p rf-orm --features sqlserver --test sqlserver_tls`.
This exercises the real client against a local TLS endpoint. The SQL Server
command below requires a separate compatible database for the SQL statements.

```rust,ignore
use rf_orm::DB;

let source = format!("sqlserver:{}", std::env::var("SQLSERVER_ADO_CONNECTION")?);
DB::register_connection("reports", &source)?;
let page = DB::using("reports", || async {
    DB::table("dbo.reports").order_by_asc("id").paginate(25, 1).await
}).await?;
```

The facade binds generated `?` placeholders as TDS parameters and supports
native `@P1`-style templates. SQL Server uses `TOP`, `OFFSET/FETCH`, and
`MERGE` in the corresponding builder operations. `insert` expects a numeric
identity value, and `insert_many` reports affected rows. Transactions pin a
session and support T-SQL savepoints. Use a confirmed database and schema with
`DB::wipe_sqlserver_schema` for ordinary tables. Typed SeaORM entities and
`Migrator` use the three SeaORM SQL backends.

## MongoDB models and direct Redis commands

Enable `rf-orm/mongodb` to use the official MongoDB Rust driver. Implement
`mongo::MongoModel` with the collection name and the BSON identity type, and
map the identity field to `_id` with Serde. A connection supplies typed model
collections. Queries use BSON filters, and results can be streamed or collected.

```rust,ignore
use rf_orm::mongo::{MongoDatabase, bson::doc};

let database = MongoDatabase::connect(mongodb_url, "library").await?;
let books = database.collection::<Book>();
let rows = books
    .query(doc! { "tenant": 5, "published": true })
    .sort(doc! { "title": 1, "_id": 1 })
    .get()
    .await?;
```

Enable `rf-orm/redis` for Redis database commands and pipelines. Select the
logical database in the URI. Use a dedicated connection for blocking commands
or commands that change connection state.

```rust,ignore
use rf_orm::redis_db::{RedisDatabase, cmd, pipe};

let redis = RedisDatabase::connect("redis://127.0.0.1:6379/2").await?;
let visits: Option<u64> = redis.command(cmd("GET").arg("visits")).await?;
let mut writes = pipe();
writes.cmd("INCR").arg("visits").cmd("INCR").arg("total-visits");
let counters: (u64, u64) = redis.transaction(writes).await?;
```

## Live database checks

The integration tests below accept disposable endpoints through environment
variables. Use dedicated fixtures, because the tests create and drop data.
MongoDB uses a unique fixture database, and Redis exercises logical databases
0 and 1. SQL Server uses a pre-existing disposable database with schema
creation rights and creates an isolated schema inside it.

| Fixture and environment variable | Command |
| --- | --- |
| SQLite, built in | `cargo test --locked -p rf-orm --test database_wipe` |
| PostgreSQL, `RF_ORM_TEST_PG_URL` | `cargo test --locked -p rf-orm --test database_wipe -- --ignored --exact postgres_wipe_scopes_ddl_and_blocks_cross_schema_dependencies` |
| MySQL, `RF_ORM_TEST_MYSQL_URL`, with database creation permissions | `cargo test --locked -p rf-orm --test database_wipe -- --ignored --exact mysql_wipe_confirms_database_and_removes_foreign_key_tables` |
| MariaDB, `RF_ORM_TEST_MARIADB_URL` using the `mysql://` scheme | `cargo test --locked -p rf-orm --test mariadb_facade -- --ignored --exact mariadb_query_builder_transactions_and_upsert_on_live_database` |
| PostgreSQL, `RF_ORM_TEST_PG_URL` | `cargo test --locked -p rf-orm --test replica_failover -- --ignored --exact postgres_read_replicas_rotate_and_fail_over_before_executing_queries` |
| PostgreSQL primary and physical standby, `RF_ORM_TEST_PG_URL` and `RF_ORM_TEST_PG_REPLICA_URL` | `cargo test --locked -p rf-orm --test replica_failover -- --ignored --exact postgres_physical_replica_serves_reads_and_sticky_writes_stay_on_primary` |
| MongoDB 8.0 service, `RF_ORM_TEST_MONGODB_URL`, such as `mongodb://127.0.0.1:27017/?tls=false&serverSelectionTimeoutMS=5000` | `cargo test --locked -p rf-orm --features mongodb --test nosql_databases -- --ignored --exact mongo_models_round_trip_on_live_database` |
| Redis service, `REDIS_URL`, such as `redis://127.0.0.1:6379` | `cargo test --locked -p rf-orm --features redis --test nosql_databases -- --ignored --exact redis_commands_transactions_and_database_selection_on_live_server` |
| SQL Server, `RF_ORM_TEST_SQLSERVER_CONNECTION` containing the ADO connection string | `cargo test --locked -p rf-orm --features sqlserver --test sqlserver_facade -- --ignored --exact sql_server_facade_supports_crud_pagination_savepoints_and_scoped_wipe` |
| SQL Server grammar, no service required | `cargo test --locked -p rf-orm --features sqlserver --lib sqlserver` |

For MongoDB and Redis in CI, provision a `mongo:8.0` service and a Redis
service. Export the runner's mapped loopback addresses through the listed
environment variables and run the two commands independently.

## Composite keyset pages

The typed `QueryBuilder::cursor_paginate` and `query_builder::paginate_keyset`
seek using the full primary key and support ascending and descending order.
The returned Serde cursor retains the key and direction for the next request.
Apply the same authorization, filters, and order to each request.

```rust,ignore
use rf_orm::query_builder::{KeysetCursor, KeysetOrder};

let current: Option<KeysetCursor<(i32, i32)>> = cursor_from_request;
let next = revisions.cursor_paginate(25, KeysetOrder::Ascending, current).await?;
```

Cursor pages own ordering, limit and offset. Use stable, non-null keys. A
page at a boundary with no matching rows returns an empty result. Separate
requests observe current data and have independent transaction snapshots.

## View wipes and typed model events

`wipe_migrate_and_seed_with` takes `WipeOptions { drop_views: true }` to
remove views inside the confirmed target. It drops PostgreSQL materialized
views in dependency order. PostgreSQL uses restrictive DDL so a dependent
object in another schema aborts the transaction. MySQL requires the
`VIEW_TABLE_USAGE` catalog, available in MySQL 8.0.13+, and visibility into
external dependent views. MariaDB releases without this catalog support the
default table wipe.

Wrap a SeaORM active model that implements `rf_orm::events::ModelEvents` in
`ModelMutation::new` for ordered save, create, update and delete hooks.
These hooks can reject a write before the transaction commits. `quietly`
skips RustForge callbacks and retains SeaORM model behaviors. Use a separate
after-commit boundary for external notifications.

```bash
cargo test --locked -p rf-orm --test keyset_pagination
cargo test --locked -p rf-orm --test model_mutation_events
cargo test --locked -p rf-orm --test database_wipe -- --ignored --exact postgres_wipe_removes_dependent_views_and_materialized_views_atomically
cargo test --locked -p rf-orm --test database_wipe -- --ignored --exact mysql_wipe_views_rejects_external_views_before_any_ddl
```

Use `RF_ORM_TEST_PG_URL` for the PostgreSQL wipe and for the opt-in
`postgres_keyset_pages_preserve_scope_and_composite_boundaries` case in
`keyset_pagination`. Use `RF_ORM_TEST_MYSQL_URL` for the MySQL wipe.

For the MySQL cursor check, set `RF_ORM_TEST_MYSQL_URL` and run
`cargo test --locked -p rf-orm --test keyset_pagination -- --ignored --exact mysql_keyset_pages_preserve_scope_and_composite_boundaries`.

The native `DB::table` facade also exposes `cursor_paginate_by` for a
selected, unique string or numeric key, including with the SQL Server
feature. The SQL Server opt-in test exercises the same cursor API. Typed
SeaORM composite cursors use the SQLite, PostgreSQL, and MySQL drivers.


## Database transport

PostgreSQL, MySQL, MariaDB, SQL Server, MongoDB, and Redis TLS connections
use TLS 1.3 with the pure ML-KEM-768 key exchange. The server must support
this named group. Clients check the certificate chain and the server name.
The certificate and its signature algorithms follow the deployment's trust
configuration. The PostgreSQL 18 fixture validates an ML-DSA-65 certificate
chain in addition to the ML-KEM-768 exchange.

| Backend | Example connection for an endpoint with a private CA |
| --- | --- |
| PostgreSQL and SeaORM | `postgres://user:password@db.example.test/db?sslmode=verify-full&sslrootcert=/run/certs/pg-ca.pem` |
| MySQL or MariaDB and SeaORM | `mysql://user:password@db.example.test/db?ssl-mode=verify_identity&ssl-ca=/run/certs/mysql-ca.pem` |
| MongoDB with the `mongodb` feature | `mongodb://db.example.test:27017/?tls=true&tlsCAFile=/run/certs/mongo-ca.pem` |
| SQL Server with the `sqlserver` feature | `sqlserver:Server=tcp:db.example.test,1433;Database=app;User ID=app;Password=fixture;Encrypt=Strict;TrustServerCertificateCA=/run/certs/sqlserver-ca.pem` |
| Redis with the `redis` feature | `rediss://db.example.test:6379/2`, with the issuing CA in the client's configured trust store |

Use URL encoding for certificate paths or passwords with reserved characters.
The certificate paths refer to files on the client. PostgreSQL's
`hostaddr=127.0.0.1` option can dial a local forwarded port while keeping
the hostname in the URL as the expected certificate name.

A server that declines TLS, selects a different key exchange group, or
presents an invalid certificate fails the connection. The familiar SQLx
`prefer`, `require`, and CA-only spellings also use full verification.
Tiberius requires encryption and forces certificate validation for ADO
connections. Redis rejects insecure `rediss` options. Redis and Tiberius
require RustForge to install the process-wide Rustls provider before any
component installs a competing provider.

Local development fixtures can explicitly select `sslmode=disable` for
PostgreSQL, `ssl-mode=disabled` for MySQL or MariaDB, and `tls=false` for
MongoDB. These modes accept loopback or Unix sockets. MongoDB plaintext
uses a direct connection to its sole seed. Redis accepts a local
`redis://127.0.0.1:6379` or Unix socket. For SQL Server, provision a
verified TLS listener even on loopback.

### Consuming RustForge from another Cargo root

Cargo applies patches from the application's root manifest. Use the driver
patches from the same RustForge revision as the framework dependency.
Paths are relative to the consuming root Cargo.toml. For example, with a
pinned RustForge checkout at `vendor/rustforge`:

```toml
[patch.crates-io]
sqlx-core = { path = "vendor/rustforge/vendor/sqlx-core" }
sqlx-postgres = { path = "vendor/rustforge/vendor/sqlx-postgres" }
sqlx-mysql = { path = "vendor/rustforge/vendor/sqlx-mysql" }
mongodb = { path = "vendor/rustforge/vendor/mongodb" }
tiberius = { path = "vendor/rustforge/vendor/tiberius" }
```

Resolve and commit the consumer's Cargo.lock after adding these entries.
The MongoDB and Tiberius patches apply when their drivers are in the graph.
If a required patch is missing, compiling `rf-orm` fails. Match any direct
SQLx, MongoDB or Tiberius dependency to the patched versions. The policy covers
connections made with those resolved drivers. Other database libraries
need their own TLS configuration.

### Transport checks

The PostgreSQL test provisions four disposable loopback peers and uses the
actual PostgreSQL TLS negotiation. It verifies a successful SQL query
through SQLx, SeaORM, and the synchronous DB facade, rejects classical,
hybrid, wrong-CA, wrong-hostname, and plaintext fallback cases, and checks
explicit loopback plaintext selection.

```bash
python3 scripts/check-db-tls-vendor.py
python3 scripts/test-db-tls-postgres.py --docker-image postgres:18-trixie@sha256:6ffe8a1f493d046f17c6ba72238347d9b9c63bf90d1dd385ecee394942eaf8bc
```

The fixture uses Python 3.11+, Docker, and an OpenSSL tool with ML-DSA-65
support. For an installed PostgreSQL 18+ linked with OpenSSL 3.5+, use
`--pg-bin /path/to/postgresql/bin` in place of `--docker-image`. In
production configure PostgreSQL with `ssl_groups=MLKEM768` and
`ssl_min_protocol_version=TLSv1.3`.

For MySQL 26.7+ built with OpenSSL 3.5+, use `tls_kex=MLKEM768`,
`tls_version=TLSv1.3`, and `force_pqc=ON`. Enable `use_pqc_sign=ON` if
using an ML-DSA certificate. MySQL 8.4 can still be used as an explicitly
plaintext loopback fixture. Set `RF_MYSQL_TLS_PURE` to a verified disposable
MySQL URL and `RF_MYSQL_TLS_WRONG_CA` to a second CA file to exercise the
native TLS path. [MySQL server TLS configuration](https://dev.mysql.com/doc/refman/26.7/en/post-quantum-crytpography-ssl.html)

```bash
docker pull mysql:26.7
bash scripts/test-db-tls-mysql.sh
cargo test --locked -p rf-orm --test mysql_tls -- --ignored --exact mysql_verified_pure_tls_round_trip
```

The MySQL fixture also provisions an application account through
`foundry database:create`, verifies the generated connection settings,
checks the negotiated ML-KEM-768 and ML-DSA-65 algorithms, and rejects
classical-only and hybrid-only peers.

The MongoDB transport check accepts `RF_MONGO_TLS_PURE`,
`RF_MONGO_TLS_CLASSICAL`, `RF_MONGO_TLS_HYBRID`, and `RF_MONGO_TLS_UNTRUSTED`
for isolated loopback TLS peers. Use `RF_MONGO_TLS_PLAINTEXT` for a local
plaintext fixture URL that has a query string, omitting `tls=false` so the
test can verify both the default and explicit selection. The shared
`rf-tls` `loopback_proxy` test can front a throwaway database with each
negotiation group when the installed MongoDB server's OpenSSL lacks the
pure group.

```bash
cargo test --locked -p rf-tls --test loopback_proxy --no-run --message-format=json
RF_TLS_FIXTURE_LISTEN=127.0.0.1:37017 RF_TLS_FIXTURE_TARGET=127.0.0.1:27017 \
  RF_TLS_FIXTURE_GROUP=MLKEM768 RF_TLS_FIXTURE_CA=/tmp/mongo-pure-ca.pem \
  /path/from/executable --ignored --exact run_loopback_proxy --nocapture
cargo test --locked -p rf-orm --features mongodb --test nosql_databases -- --ignored --exact mongo_requires_verified_pure_ml_kem
```

Use the `loopback_proxy` executable reported by Cargo. Start the
`X25519` and `X25519MLKEM768` fixture peers on separate loopback ports
with different CA files. Use another peer's CA file when testing rejection
of an untrusted certificate.

For MySQL, MariaDB, Redis, MongoDB, and SQL Server, the live database
checks above can take the corresponding verified TLS URLs. Provision a
server that supports pure ML-KEM-768. The SQL Server check requires an
existing authorized SQL Server instance.
