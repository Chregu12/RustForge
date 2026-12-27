# rf-search

Search model data with the in-memory, PostgreSQL, Meilisearch, or Algolia
driver. Integrate semantic search with pgvector by enabling `semantic`,
or use `semantic-orm` for RustForge's ORM query facade.

## Model indexing with Scout

Implement `Searchable` on a model and use its stable index key.
`Scout::sync` upserts eligible records after the source transaction commits
and removes records for which `should_be_searchable` returns false.
`Scout::remove` removes a deleted record. `Scout::import` indexes eligible
records from a paginated source stream in batches. Replaying a batch upserts
the same keys. `Scout::flush` clears a detached search index.
PostgreSQL text search reads live source rows. Its expression index updates
transactionally. Use `PostgresSearchDriver::drop_fts_index` to remove the GIN
optimization while preserving search over the source table. For
`SearchableOrmModel` implementations, use `OrmSearchHelper::sync_model`.

```rust,no_run
use std::num::NonZeroUsize;
use futures::Stream;
use rf_search::{Result, Scout, SearchDriver, Searchable};

async fn import_posts<D, T, S>(driver: &D, source: S) -> Result<usize>
where
    D: SearchDriver,
    T: Searchable,
    S: Stream<Item = Result<T>>,
{
    Scout::new(driver).import(source, NonZeroUsize::new(100).unwrap()).await
}
```

Use `SearchOptions::filter`, `where_in`, and `where_not_in` for filters on
model-declared `filterable_fields`. Set filters combine with other filters using
AND. An empty inclusion list has no matches. An empty exclusion list adds no
restriction. Indexed field types, case sensitivity and missing attributes
follow the engine's behavior. Use scalar filter values for portable queries.

```rust,no_run
use std::num::NonZeroUsize;
use rf_search::{Result, Scout, SearchDriver, SearchOptions, SearchResult, Searchable};

async fn active_page<D: SearchDriver, T: Searchable>(
    driver: &D,
) -> Result<SearchResult<T::Model>> {
    let options = SearchOptions::new()
        .where_in("status", ["open", "paid"])
        .where_not_in("visibility", ["private"]);
    Scout::new(driver)
        .paginate::<T>("rust", NonZeroUsize::MIN, NonZeroUsize::new(20).unwrap(), options)
        .await
}
```

`Scout::paginate` accepts a one-based page number and returns the matching
document count as reported by the configured engine. For Meilisearch's
offset queries this count is an estimate.

`Scout::sync_settings` applies model settings through a configurable driver.
For Meilisearch import workers that need searchable results immediately,
enable `MeilisearchDriver::with_confirmed_writes` to await provider tasks.
Without that flag, the write methods return after the task is accepted.
Meilisearch search supports model-allowlisted filters, sort fields,
highlighting, and provider ranking scores.
[Laravel 13 Scout](https://laravel.com/docs/13.x/scout)

For Algolia, sorted queries use standard index replicas. `sync_settings`
applies searchable and faceting fields, preserves existing replicas, and
provisions the ascending and descending replicas declared by sortable fields.
It waits for the provider's index and replica settings tasks. Standard
replicas duplicate index data and can incur provider storage charges.
`AlgoliaDriver::with_confirmed_writes` also waits for ordinary indexing,
update, and removal tasks when an import requires search-visible records.

## Automatic Scout synchronization after commit

Enable `scout-orm` for applications writing through the RustForge `DB` facade.
Create a `ScoutIndexer` and run its worker once per model index in the
application process. The observer binds to one registered, named connection.
Its loader reads the latest committed model from that connection's primary.

```rust,no_run
use std::{num::NonZeroUsize, sync::Arc};
use rf_orm::DB;
use rf_search::{
    drivers::InMemoryDriver, orm_integration::SearchableOrmModel,
    scout_observer::ScoutIndexer, Result as SearchResult,
};

async fn update_post<M, F, L>(load: L) -> Result<(), Box<dyn std::error::Error>>
where
    M: SearchableOrmModel + 'static,
    F: std::future::Future<Output = SearchResult<Option<M>>> + Send + 'static,
    L: Fn(String) -> F + Send + Sync + 'static,
{
    // Register content during startup. The loader uses DB::select_from_write_connection.
    let (indexer, worker) = ScoutIndexer::new(
        Arc::new(InMemoryDriver::new()),
        "content",
        NonZeroUsize::new(128).unwrap(),
        load,
    )?;
    let consumer = tokio::spawn(worker.run(|_, error| eprintln!("Scout indexing: {error}")));
    let receipt = DB::using("content", || async {
        let (_, receipt) = indexer.mutate(|| async {
            let id = "post-1";
            let changed = DB::update(
                "UPDATE posts SET title = ? WHERE id = ?",
                &[serde_json::json!("Published"), serde_json::json!(id)],
            )?;
            Ok((changed, id.to_owned()))
        }).await.map_err(|error| error.to_string())?;
        Ok(receipt)
    }).await?;
    receipt.wait().await?;
    drop(indexer);
    consumer.await?;
    Ok(())
}
```

`mutate` reserves capacity before writing. It starts a facade transaction
or creates a savepoint in the current async facade transaction and registers
the affected key for synchronization after the outer commit. The worker
reloads current state and upserts eligible records. A deleted or ineligible
record is removed from the index. For existing repository transaction code,
call `sync_after_commit` after the write inside that same transaction. Wait for
the receipt after the outer transaction finishes. Failed commits, savepoint
rollbacks and cancellation release their pending capacity. A full backlog
returns `ScheduleError::Backpressure` before `mutate` writes to the database.
An indexing error arrives after commit and is available through both the
receipt and the worker's error callback.

This integration applies to index-aware mutations on the configured source
connection. Keep that connection registered while the worker is active and
use one consumer for the model index. Drop the observer handles to drain
the channel when stopping the application. The bounded queue lives in this
process. For crash-durable indexing across independent writers and workers,
use the durable Scout outbox below. Live PostgreSQL text search already sees
committed rows directly.

```sh
cargo test --locked -p rf-search --features scout-orm --test scout_after_commit
# Optional native Typesense fixture with RF_TYPESENSE_TEST_URL and RF_TYPESENSE_TEST_KEY.
cargo test --locked -p rf-search --features scout-orm,typesense --test scout_after_commit -- --include-ignored
```

## Durable Scout indexing

With `scout-orm`, initialize `ScoutOutbox::open::<Post>("content")` after
registering the named SQLite or PostgreSQL source connection. The initializer
creates the outbox table and its index. Use SQLite 3.35+ or PostgreSQL 13+.
Call `outbox.mutate` with the same closure shape as `ScoutIndexer::mutate` in
the example above. It returns the value from the source write. To enroll a
manual repository mutation, call `outbox.record(model_key)` inside its source
transaction. Source writes and outbox updates commit together, including
writes nested in an outer transaction with savepoints.

In a separate worker, call `outbox.drain_once(&driver, load)` repeatedly.
Use the primary for the loader and return `None` for a deleted record.
When the result is `Idle`, pause briefly before polling again. Retry worker
errors with backoff and report them to your application monitoring. Workers
use database-clock leases and agree on one claim at a time for each model key.
A commit during reconciliation increments the revision so the changed row will
be indexed again. If a writer or worker exits abruptly, committed keys and
expired claims remain available. Index operations must be idempotent by key.
A search backend can apply a request after its client times out. Recovery is
at least once, and ordering after such an uncertain response depends on the
destination's capabilities. The source database owns its own retention and
backup configuration.

```sh
cargo test --locked -p rf-search --features scout-orm --test scout_outbox
# Point RF_SCOUT_TEST_POSTGRES_URL to an empty disposable PostgreSQL database.
cargo test --locked -p rf-search --features scout-orm --test scout_outbox -- --include-ignored
```

## PostgreSQL semantic search

Enable the optional `semantic` feature to search existing PostgreSQL tables or
views with pgvector and any `rf_ai::EmbeddingProvider`. A query can also use a
precomputed embedding. Configure the provider to use the model that created the
stored embeddings. The application manages embeddings and owns the table.

Run these statements in your application's database migrations:

```sql
CREATE EXTENSION IF NOT EXISTS vector;

CREATE TABLE documents (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    workspace_id text NOT NULL,
    category text NOT NULL,
    embedding vector(1536)
);

CREATE INDEX documents_workspace_category_idx ON documents (workspace_id, category);
```

The scope column and additional equality filters accept PostgreSQL `text` and
`varchar` columns. Pass the workspace ID from the authenticated application
context. The query includes that scope even when additional filters are
supplied. For a custom database search path, include the trusted schema that
owns pgvector's type and operators.

```rust,no_run
use rf_ai::EmbeddingProvider;
use rf_search::semantic::{PgVectorQuery, SemanticOptions, SemanticSearch, SemanticSearchError};
use sqlx::PgPool;

async fn find_documents(
    pool: &PgPool,
    provider: impl EmbeddingProvider,
    authorized_workspace: &str,
    text: &str,
) -> Result<Vec<rf_search::semantic::SemanticHit>, SemanticSearchError> {
    let query = PgVectorQuery::new("public.documents", "id", "embedding", "workspace_id", 1536)?
        .with_filter_columns(&["category"])?;
    let search = SemanticSearch::new(query, provider);
    let mut options = SemanticOptions::new(10).with_filter("category", "guides");
    options.max_distance = Some(0.4); // cosine similarity >= 0.6
    search.search(pool, text, authorized_workspace, &options).await
}
```

Results include the model key and the distance. The smallest distance comes
first, with the row key breaking ties. Cosine uses `1 - similarity`, Euclidean
uses L2 distance, and dot product uses the negative inner product. The inclusive
maximum distance uses the selected metric's units. Null and undefined distances
are omitted. The application can use result keys to load its models.

To read your own pending database writes, generate the embedding with
`search.embed_query(text).await?` and then call
`query.search(&mut *transaction, &embedding, authorized_workspace, &options).await?`
on a clone of the configured query, or call `search.search(&mut *transaction, ...)`.
The precomputed path lets the provider request complete before the transaction
opens. Application migrations manage pgvector and database indexes. The
application controls document indexing and embedding model changes.

Run the integration test against a disposable PostgreSQL database with pgvector:

```bash
RF_SEARCH_TEST_POSTGRES_URL=postgres://localhost/rf_search_test \
  cargo test -p rf-search --features semantic --test semantic_postgres -- --ignored
```

The test creates a session-local table and starts its own loopback embedding mock.

## Manage a semantic index

Use `SemanticIndex` when you want RustForge to manage a dedicated vector
table. Enable `semantic` and install pgvector separately. Initialize the table
once, embed and upsert documents in batches, and use the source record's
monotonic revision on every change. Delete operations leave a tombstone so
an older queued update cannot bring a removed document back. Treat scope
and record IDs as immutable. Keep model changes in a separate index table
and backfill that table before switching reads.

```rust,no_run
use rf_ai::OpenAiProvider;
use rf_search::semantic::{AnnIndex, AnnTuning, DistanceMetric, SemanticDocument, SemanticIndex, SemanticOptions, SemanticSearchError};
use serde_json::json;
use sqlx::PgPool;

async fn search(pool: PgPool, key: String, authorized_scope: &str)
    -> Result<Vec<rf_search::semantic::SemanticHit>, SemanticSearchError>
{
    let provider = OpenAiProvider::new(key).with_embedding_model("text-embedding-3-small")
        .with_embedding_dimensions(1536);
    let index = SemanticIndex::new(pool, provider, "public", "semantic_documents", 1536)?;
    index.initialize().await?;
    index.upsert(authorized_scope, &[SemanticDocument {
        id: "manual-42".into(),
        revision: 1,
        text: "Connect to the primary database".into(),
        metadata: json!({"title": "Database manual"}),
    }]).await?;
    // Run index creation once during provisioning or an online migration.
    index.create_ann_index("semantic_documents_hnsw", DistanceMetric::Cosine,
        AnnIndex::Hnsw { m: 16, ef_construction: 64 }, true).await?;
    index.search_ann(authorized_scope, "How do I connect?",
        &SemanticOptions::new(10), AnnTuning::Hnsw { ef_search: 40, iterative: true }).await
}
```

The index supports exact ranking and PostgreSQL-planned HNSW or IVFFlat
queries. Enable HNSW iterative scans on pgvector 0.8 or later. Build IVFFlat
after loading the initial data and tune its list and probe counts against
the actual workload. Filter selectivity can reduce approximate result count.
`search` provides exact results. `drop_ann_index` drops only an ANN index
belonging to this table.

### Run the PostgreSQL integration tests

Use a disposable PostgreSQL database, then set `RF_SEARCH_TEST_POSTGRES_URL`
to its loopback URL. The example uses the exact pgvector image used for the
local proof and fixture-only credentials. Run the commands from the project
root in a CI shell with Docker. Keep the port isolated per job.

```bash
image=pgvector/pgvector:1.0.0-pg15-bookworm@sha256:b596c2b56a08e90fba3d05ca83d3b9835894329821afa0f1592a273ab573afc0
container=$(docker run --rm -d -e POSTGRES_USER=rf_semantic -e POSTGRES_PASSWORD=rf_fixture_ci \
  -e POSTGRES_DB=rustforge_test -p 127.0.0.1::5432 --tmpfs /var/lib/postgresql/data:rw,size=256m "$image")
trap 'docker stop "$container" >/dev/null' EXIT
until docker exec "$container" pg_isready -h 127.0.0.1 -U rf_semantic -d rustforge_test; do sleep 1; done
docker exec "$container" psql -v ON_ERROR_STOP=1 -U rf_semantic -d rustforge_test -c "CREATE EXTENSION vector"
export RF_SEARCH_TEST_POSTGRES_URL="postgresql://rf_semantic:rf_fixture_ci@$(docker port "$container" 5432/tcp)/rustforge_test?sslmode=disable"

cargo test --locked -p rf-search --features semantic-orm,all-drivers
cargo test --locked -p rf-search --features semantic-orm,all-drivers --test semantic_index -- --ignored
cargo test --locked -p rf-search --features semantic-orm,all-drivers --test semantic_postgres -- --ignored
cargo test --locked -p rf-search --features semantic-orm,all-drivers --test vector_facade -- --ignored
```

`semantic_index` runs the index lifecycle and exercises both ANN methods.
The native embedding and Cohere reranking clients send requests to HTTP
fixtures started by the test. `SemanticIndex::rerank` retrieves a bounded
set of authorized candidates in one PostgreSQL snapshot, closes the read
transaction, and passes candidate text to the selected reranker. Its results
contain both the original embedding distance and the reranker score. No external API keys are required. Production performance and recall
depend on model dimensions, data distribution, and the chosen index tuning.

## Use the DB facade with pgvector

Enable `semantic-orm` and bring `rf_search::semantic::VectorQueryExt` into scope.
Use a nonzero vector with the stored dimension and embedding model. Authorize
the tenant before issuing the query.

```rust
use rf_orm::DB;
use rf_search::semantic::VectorQueryExt;

let matches = DB::table("documents")
    .select(&["id", "title"])
    .where_eq("tenant_id", authorized_tenant)
    .select_vector_distance("embedding", &embedding, "distance")?
    .where_vector_similar_to("embedding", &embedding, 0.75)?
    .order_by_asc("id")
    .limit(10)
    .get().await?;
```

The similarity filter is inclusive and adds nearest-first ordering.
`where_vector_similar_to_unordered` leaves ordering to the application.
`where_vector_distance_less_than` applies a strict upper bound on cosine
distance. Pass single column names or aliases. Embeddings and thresholds
are bound values. The [facade tests](tests/vector_facade.rs) check filtering,
distance, deterministic pagination and unsupported drivers.

With `RF_SEARCH_TEST_POSTGRES_URL` set to an isolated loopback database with
pgvector installed, run
`cargo test --locked -p rf-search --features semantic --test vector_facade -- --include-ignored`.

## Documentation

For detailed documentation, run:

```bash
cargo doc --package rf-search --open
```

## License

This project is licensed under the MIT OR Apache-2.0 license.

## Contributing

Contributions are welcome! Please see the main RustForge repository for guidelines.

## Part of RustForge

This crate is part of [RustForge](https://github.com/RustForge/RustForge), a comprehensive full-stack application framework for Rust.

## Typesense for Scout

Enable `typesense` or `all-drivers`. Create a `drivers::TypesenseDriver` from
your server URL and an API key appropriate for its collections, then use
`create_collection::<Model>(fields)` with the application's Typesense field
schema. For schema changes, use Typesense collection administration. Ensure
configured filter and sort fields have the corresponding schema options.

Use `Scout::import` for batched upserts, `sync` after model commits, `remove`
after row deletion and `flush` to clear indexed documents while retaining
the collection schema. Bulk import checks every acknowledgement because
Typesense can return HTTP 200 when individual documents fail. Completed writes
remain durable and replaying stable IDs safely upserts them. Search supports
literal filter values on declared fields, highlighting, sorting and offset
pagination.

```sh
cargo test --locked -p rf-search --features typesense --test typesense_scout
```

The regular test uses an isolated HTTP fixture to verify wire formats and
partial errors. For a real Typesense run, set `RF_TYPESENSE_TEST_URL` and
`RF_TYPESENSE_TEST_KEY` to a new disposable instance and run the ignored test.
That test creates and truncates a collection called `rf_scout_test`. It was
verified against native Typesense 30.2 with a temporary data directory, API
and peering addresses bound to loopback, two request threads and a 4 MiB
RocksDB write buffer. Use separate free API and peering ports for concurrent
CI jobs.

```sh
cargo test --locked -p rf-search --features typesense --test typesense_scout real_typesense -- --ignored
```

[Typesense HTTP document operations](https://typesense.org/docs/29.1/api/documents.html)


## HTTPS transport

Algolia, Meilisearch, Typesense and Turbopuffer HTTP clients use RustForge's TLS 1.3 transport with pure
ML-KEM-768 key exchange and WebPKI certificate verification. HTTPS peers
must support the same group. The clients disable redirects and preserve
explicit loopback HTTP endpoints for local fixtures.


## Turbopuffer for Scout

Enable `turbopuffer` or `all-drivers` and use
`drivers::TurbopufferDriver::new(region, api_key)`. The provider uses the
model's index name as its namespace. Scout import and sync perform batch
upserts. Removing a record deletes its ID, and flush deletes the entire
namespace. Search combines BM25, filters and offset pagination. It obtains
the matching total and page in one snapshot. `health_check` requires the
provider's list permission.

For precomputed embeddings, configure `with_vector_dimensions(dimensions)`
and include the vector as the searchable model's `vector` property. Use
`semantic` for cosine similarity and `hybrid` for weighted reciprocal rank
fusion. Alternatively, opt into provider-billed embeddings with
`with_native_embeddings(model, dimensions)`, then call `semantic_text`
or `hybrid_text`. The native mode indexes the text formed from searchable
string fields. Choose a model and dimensions before importing documents.
The driver supports exact string metadata filters, returns the provider
ranking, and returns HTML-escaped highlighted snippets for declared searchable fields in keyword queries. Existing collections need a Scout reimport to populate the highlight fields.

```sh
cargo test --locked -p rf-search --features turbopuffer --test turbopuffer_scout
```

This suite uses a disposable loopback HTTP fixture and verifies import,
sync, namespace flush, snapshot counting, ANN and weighted hybrid payloads.
It uses no hosted API key or billed model.

[Laravel Scout semantic search](https://laravel.com/docs/13.x/scout#semantic-search) ·
[Turbopuffer query API](https://turbopuffer.com/docs/query/) ·
[Turbopuffer embedding schema](https://turbopuffer.com/docs/embedding/)
