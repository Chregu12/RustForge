# rf-eloquent

RustForge provides typed relationships, query scopes, casts and model events on
top of SeaORM. Import the crate directly or use `rf::data::eloquent` from the
framework facade. `rf::data` also exposes the separate `rf-orm` API.

## Read relationships

Pass a database connection and typed columns to the helpers. In this example
`post` is an application entity whose `author_id` refers to a user.

```rust
use rf::data::eloquent::{has_many, HasManyRef};

let posts = has_many::<post::Entity, post::Model, _>(
    &db, author_id, post::Column::AuthorId,
).await?;

let count = HasManyRef::<post::Entity>::new(post::Column::AuthorId, author_id)
    .limit(10)
    .count(&db)
    .await?;
```

`count` preserves the query's limit. `exists` and `count` run in the database.
`has_one`, `belongs_to`, `belongs_to_many` and `has_many_through` support
`FromQueryResult` projections. `ConcreteEagerLoader::load_belongs_to_many`
returns a group for every requested parent, including an empty group if no
row matches. See the [SQLite, PostgreSQL and MySQL cases](tests/eager_pivot.rs).

## Batch related rows

Implement `EagerLoadable` on the model to supply the primary key and store
each returned `Vec<Related>`. Register relations on a loader with the
connection for the current request. The [working tree example](tests/eager_pivot/registry.rs)
uses the same model for both parent and child.

```rust
use rf::data::eloquent::{EagerLoader, WithEagerLoad};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

let mut loader = EagerLoader::new(db.clone());
loader.register_has_many::<node::Model, node::Entity>(
    "children", node::Column::ParentId,
)?;
let roots = node::Entity::find()
    .filter(node::Column::ParentId.eq(0))
    .with("children.children")
    .all(&loader)
    .await?;
```

Use `register_has_many_where` to constrain a relation. Use `load` on rows
already in memory. `load_query` keeps the caller's base query. The loader
validates paths, merges shared prefixes and attaches results after all
requested batches succeed. A custom `RelationshipLoader` supplies its own
query and must enforce its own access rules.

`eager_loading_optimized::OptimizedEagerLoader` supports `batch_size` and
`with_parallel` with a configurable concurrency limit. Its query count
includes base queries and loader invocations. Custom loaders can run
additional SQL.

## Scope boundaries

Register named filters once at startup. A captured fixed tenant ID in a
process-wide registration would affect every request. Pass request-specific
conditions through the base query and the registered relation conditions.

```rust
use rf::data::eloquent::{add_global_scope, ScopeBuilder, without_global_scopes_async};
use sea_orm::{ColumnTrait, QueryFilter};

add_global_scope::<post::Entity, _>("published", |q| {
    q.filter(post::Column::Published.eq(true))
});
let public = ScopeBuilder::<post::Entity>::new().get(&db).await?;

// Perform the authorization check before this administrative read.
let all = without_global_scopes_async::<post::Entity, _>(
    vec!["published".into()],
    async { ScopeBuilder::<post::Entity>::new().get(&db).await },
).await?;
```

Filters run in name order on scope builders, typed relationship reads, soft
delete helpers and built-in eager loads. A typed pivot read applies filters to
both entities. A polymorphic pivot supplied by table name applies the endpoint
entity filters and its exact morph discriminator. `with_trashed` changes the
helper's deletion predicate and leaves registered filters in place.

Use `without_global_scopes` for synchronous construction. For async reads,
construct the query inside `without_global_scopes_async`. Exclusions nest and
expire on completion, panic or cancellation. Concurrent tasks and spawned
children keep their filters. A previously constructed query keeps its
predicates. Direct SeaORM queries require `apply_global_scopes`. Raw SQL,
custom code and writes require explicit authorization.
[Isolation tests](tests/global_scopes.rs) cover those execution boundaries.

## Write links

`attach` inserts a link. `detach` removes a single ID or all links for the
parent when the related ID is `None`. `sync` replaces the complete link set
for one parent in one transaction. Use two distinct, non-null ID columns, a
unique constraint on the pair and defaults for extra columns on new rows.
The pivot model must describe the table. Use matching key types and canonical
strings for keys with a database-specific collation.

Repeated IDs are collapsed. Existing links keep their additional attributes.
An empty list removes the parent's links. A database error rolls back the
change. Retry the entire operation on a serialization conflict. See the
[multi-batch rollback tests](tests/eager_pivot/sync.rs).

Polymorphic many-to-many mutations support SQLite and PostgreSQL. The
[forward and inverse tests](tests/polymorphic_pivot_mutations.rs) exercise
64-bit keys, exact type matching, failed writes and concurrent changes.
[Cast tests](tests/cycle8_casting.rs) cover the optional `encryption` feature.

## Run the checks

From the workspace root, run `cargo test --locked -p rf-eloquent --all-features`.
The service tests are opt-in. Use `scripts/test-mysql-orm.sh` with Docker for
MySQL. For PostgreSQL use disposable loopback databases and the variables
`RF_ELOQUENT_TEST_PG_URL` and `RF_ELOQUENT_MORPH_TEST_PG_URL` from the
[backend workflow](../../.github/workflows/ci.yml).

## Serialize models and loaded relationships

`ModelSerialization` uses a Serde model object or a typed attribute source.
Apply `only`, `make_hidden`, and `make_visible` to scalar fields and
relationships. Appended attributes run only when visible. Register custom date
formats and `HasCasts` attributes on the same projection.

```rust,ignore
use rf_eloquent::ModelSerialization;

let posts = ModelSerialization::<post::Model>::new().only(["id", "title"]);
let user_json = ModelSerialization::<User>::new()
    .make_hidden(["password", "remember_token"])
    .append("display_name", |user| user.name.to_uppercase())
    .eager_many("posts", posts);
let document = user_json.to_value(&user)?;
```

Loaded relations use their own visibility rules and an empty loaded to-many
relation serializes as an array. A relation absent from the model's eager cache
is omitted. The projection never issues a query.

Import `ModelCollection` to find, merge, deduplicate, intersect or exclude
records using SeaORM's primary key, including composite keys. Merges keep the
first position of a key and the most recent model with that key.

```bash
cargo test --locked -p rf-eloquent --test model_serialization
```

The integration test uses a real SQLite connection with no external service.

## Restore model collections in workers

`ModelReferences` is a Serde job payload that records primary keys and the
eager relationship paths attached to each record. It reloads rows and
relations from the worker's connection, preserving input order and duplicate
references. Payloads that omit `version` and per-model `relations` are read
as version 1 key-only references.

```rust,ignore
use rf_eloquent::ModelReferences;

let references = ModelReferences::capture(
    &orders, |order| order.id, |_| vec!["items".into()],
);
let bytes = serde_json::to_vec(&references)?;

// In the worker, register the current tenant policy on its eager loader.
let references: ModelReferences<i64> = serde_json::from_slice(&bytes)?;
let orders = references.restore(authorized_orders, &worker_loader, &["items"], hydrate).await?;
```

Report the requested paths including any nested paths known to have completed.
Only paths with a loaded root enter the payload. The worker applies a relation
allowlist and the current query scopes to every load. Use `without_relations`
for key-only jobs. A deleted or inaccessible record fails restoration, and
the caller decides whether to drop or retry the job.

```bash
cargo test --locked -p rf-eloquent --test model_serialization
```

The restart test persists a job and SQLite database, closes the connection,
and restores the models and their authorized relations in another process.

### Scope exclusions in nested predicates

`ScopedCondition` carries named exclusions from nested WHERE groups to the
whole select. Build it against an unscoped SeaORM query. The builder preserves
explicit predicates, including application-supplied tenant conditions.

```rust,ignore
use rf_eloquent::ScopedCondition;
use sea_orm::{ColumnTrait, EntityTrait};

let items = ScopedCondition::all()
    .predicate(item::Column::TenantId.eq(tenant_id))
    .nested(
        ScopedCondition::any()
            .predicate(item::Column::Id.eq(first_id))
            .predicate(item::Column::Id.eq(second_id))
            .without_global_scope("visible"),
    )
    .apply(item::Entity::find());
```

Run `cargo test --locked -p rf-eloquent --test global_scopes` for the
nested-exclusion and isolation checks.

## MongoDB document models

Enable `mongodb` to use `rf_eloquent::mongo`. Implement `MongoModel` for
the BSON collection and `MongoEntity` for the typed identity, default
scope and optional write hooks. Open `MongoRepository::<YourModel>` from
an existing `MongoDatabase` to query and write documents or resolve typed
relationships. In applications using `rf`, enable `mongodb` and import
the same types through `rf::eloquent_mongo`.

The data compatibility guide documents the replica-set fixture, live test
command and behavior around transactional and bulk writes.
[MongoDB document models](../../docs/LARAVEL_13_DATA.md#mongodb-document-models)
