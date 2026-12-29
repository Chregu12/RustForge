//! Schema and write-side support for an application-managed vector index.

use std::collections::HashSet;

use rf_ai::{EmbeddingProvider, RerankDocument, RerankProvider, Reranker};
use rf_vector::{pgvector, Vector};
use serde_json::Value;
use sqlx::{AssertSqlSafe, PgPool, Postgres, QueryBuilder};

use super::{
    DistanceMetric, PgVectorQuery, SemanticHit, SemanticOptions, SemanticSearch,
    SemanticSearchError,
};
use crate::postgres_identifier::quote_identifier;

const MAX_BATCH_SIZE: usize = 256;
const MAX_ANN_DIMENSIONS: usize = 2_000;

/// A source document under its immutable ID and monotonically increasing revision.
#[derive(Debug, Clone)]
pub struct SemanticDocument {
    pub id: String,
    pub revision: i64,
    pub text: String,
    pub metadata: Value,
}

/// A scoped candidate after application-selected reranking.
#[derive(Debug, Clone)]
pub struct SemanticRankedDocument {
    pub document: SemanticDocument,
    pub embedding_distance: f64,
    pub relevance_score: f64,
}

/// ANN index parameters. pgvector also supports exact queries without an ANN index.
#[derive(Debug, Clone, Copy)]
pub enum AnnIndex {
    Hnsw { m: u16, ef_construction: u16 },
    IvfFlat { lists: u16 },
}

impl AnnIndex {
    fn definition(self) -> Result<(&'static str, String), SemanticSearchError> {
        match self {
            Self::Hnsw { m, ef_construction }
                if (2..=100).contains(&m)
                    && (m.saturating_mul(2)..=1000).contains(&ef_construction) =>
            {
                Ok((
                    "hnsw",
                    format!("m = {m}, ef_construction = {ef_construction}"),
                ))
            }
            Self::IvfFlat { lists } if (1..=32768).contains(&lists) => {
                Ok(("ivfflat", format!("lists = {lists}")))
            }
            _ => Err(SemanticSearchError::InvalidQuery(
                "invalid ANN index parameters",
            )),
        }
    }
}

/// Runtime tuning scoped to one query transaction.
#[derive(Debug, Clone, Copy)]
pub enum AnnTuning {
    /// Enable strictly ordered iterative scans on pgvector 0.8 or newer.
    Hnsw { ef_search: u16, iterative: bool },
    /// Online queries can search more lists than the index default.
    IvfFlat { probes: u16 },
}

impl AnnTuning {
    fn settings(self) -> Result<Vec<(&'static str, String)>, SemanticSearchError> {
        match self {
            Self::Hnsw {
                ef_search,
                iterative,
            } if (1..=1000).contains(&ef_search) => Ok(vec![
                ("hnsw.ef_search", ef_search.to_string()),
                (
                    "hnsw.iterative_scan",
                    if iterative { "strict_order" } else { "off" }.into(),
                ),
            ]),
            Self::IvfFlat { probes } if (1..=32768).contains(&probes) => {
                Ok(vec![("ivfflat.probes", probes.to_string())])
            }
            _ => Err(SemanticSearchError::InvalidQuery(
                "invalid ANN query parameters",
            )),
        }
    }
}

fn opclass(metric: DistanceMetric) -> &'static str {
    match metric {
        DistanceMetric::Cosine => "vector_cosine_ops",
        DistanceMetric::Euclidean => "vector_l2_ops",
        DistanceMetric::DotProduct => "vector_ip_ops",
    }
}

/// Manages an isolated index table and exposes scoped create, update, delete
/// and search operations. Source mutations must use strictly newer revisions.
///
/// Deploy the pgvector extension before calling [Self::initialize]. To avoid
/// mixing incompatible embeddings, assign a table per model and dimension.
pub struct SemanticIndex<P> {
    pool: PgPool,
    search: SemanticSearch<P>,
    schema: String,
}

impl<P: EmbeddingProvider> SemanticIndex<P> {
    pub fn new(
        pool: PgPool,
        provider: P,
        schema: &str,
        table: &str,
        dimensions: usize,
    ) -> Result<Self, SemanticSearchError> {
        let schema_quoted = quote_identifier(schema)?;
        quote_identifier(table)?;
        let query = PgVectorQuery::new(
            &format!("{schema}.{table}"),
            "id",
            "embedding",
            "scope",
            dimensions,
        )?;
        Ok(Self {
            pool,
            search: SemanticSearch::new(query, provider),
            schema: schema_quoted,
        })
    }

    /// Create the non-destructive schema. PostgreSQL's vector type and
    /// operators must be visible on the connection search path.
    pub async fn initialize(&self) -> Result<(), SemanticSearchError> {
        let table = &self.search.query.table;
        let dimensions = self.search.query.dimensions;
        let mut tx = self.pool.begin().await?;
        // Serialize concurrent first-time initializers without locking the table
        // during normal indexing operations.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
            .bind(table)
            .execute(&mut *tx)
            .await?;
        sqlx::query(AssertSqlSafe(format!(
            "CREATE TABLE IF NOT EXISTS {table} (
                scope text NOT NULL, id text NOT NULL, revision bigint NOT NULL CHECK (revision >= 0),
                body text, metadata jsonb, embedding vector({dimensions}),
                PRIMARY KEY (scope, id),
                CHECK ((embedding IS NULL) = (body IS NULL)),
                CHECK ((embedding IS NULL) = (metadata IS NULL))
            )"
        ))).execute(&mut *tx).await?;
        let embedding_type = sqlx::query_scalar::<_, String>(
            "SELECT format_type(atttypid, atttypmod) FROM pg_attribute
             WHERE attrelid = to_regclass($1) AND attname = 'embedding' AND NOT attisdropped",
        )
        .bind(table)
        .fetch_one(&mut *tx)
        .await?;
        if embedding_type != format!("vector({dimensions})") {
            return Err(SemanticSearchError::InvalidQuery(
                "index table has incompatible vector dimensions",
            ));
        }
        tx.commit().await?;
        Ok(())
    }

    /// Create a named ANN index. With `concurrently` the build permits writes.
    /// A failed concurrent build can leave an invalid index. Inspect and drop
    /// it before retrying. For IVFFlat, load the initial data before building.
    pub async fn create_ann_index(
        &self,
        name: &str,
        metric: DistanceMetric,
        settings: AnnIndex,
        concurrently: bool,
    ) -> Result<(), SemanticSearchError> {
        let query = &self.search.query;
        if query.dimensions > MAX_ANN_DIMENSIONS {
            return Err(SemanticSearchError::InvalidQuery(
                "vector ANN indexes support at most 2000 dimensions",
            ));
        }
        let index = quote_identifier(name)?;
        let (method, settings) = settings.definition()?;
        let table = &query.table;
        let opclass = opclass(metric);
        let lock = if concurrently { " CONCURRENTLY" } else { "" };
        sqlx::query(AssertSqlSafe(format!(
            "CREATE INDEX{lock} {index} ON {table} USING {method} (embedding {opclass}) WITH ({settings})"
        ))).execute(&self.pool).await?;
        Ok(())
    }

    /// Drop an index belonging to this table. Missing indexes return false.
    pub async fn drop_ann_index(&self, name: &str) -> Result<bool, SemanticSearchError> {
        let quoted_name = quote_identifier(name)?;
        let table = &self.search.query.table;
        let schema = &self.schema;
        let mut tx = self.pool.begin().await?;
        sqlx::query(AssertSqlSafe(format!(
            "LOCK TABLE {table} IN SHARE UPDATE EXCLUSIVE MODE"
        )))
        .execute(&mut *tx)
        .await?;
        let belongs = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (
              SELECT 1 FROM pg_index AS idx
              JOIN pg_class AS i ON i.oid = idx.indexrelid
              JOIN pg_am AS method ON method.oid = i.relam
              WHERE idx.indrelid = to_regclass($1) AND i.relname = $2
                AND method.amname IN ('hnsw', 'ivfflat'))",
        )
        .bind(table)
        .bind(name)
        .fetch_one(&mut *tx)
        .await?;
        if belongs {
            sqlx::query(AssertSqlSafe(format!("DROP INDEX {schema}.{quoted_name}")))
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(belongs)
    }

    /// Embed and atomically upsert a batch. Late and replayed revisions are
    /// ignored, including writes arriving after a deletion tombstone.
    pub async fn upsert(
        &self,
        scope: &str,
        documents: &[SemanticDocument],
    ) -> Result<u64, SemanticSearchError> {
        check_scope(scope)?;
        if documents.is_empty() {
            return Ok(0);
        }
        if documents.len() > MAX_BATCH_SIZE {
            return Err(SemanticSearchError::InvalidQuery(
                "semantic indexing supports at most 256 documents per batch",
            ));
        }
        let mut ids = HashSet::new();
        for document in documents {
            check_identity(scope, &document.id, document.revision)?;
            if document.text.trim().is_empty()
                || !document.metadata.is_object()
                || !ids.insert(&document.id)
            {
                return Err(SemanticSearchError::InvalidQuery(
                    "index documents need unique IDs, text and object metadata",
                ));
            }
        }
        let inputs = documents
            .iter()
            .map(|document| document.text.clone())
            .collect::<Vec<_>>();
        let vectors = self.search.provider.embed(&inputs).await?;
        if vectors.len() != documents.len() {
            return Err(SemanticSearchError::InvalidQuery(
                "provider returned a different number of embeddings",
            ));
        }
        let mut parameters = Vec::with_capacity(vectors.len());
        for vector in vectors {
            let vector = Vector::new(vector);
            self.search.query.validate_dimensions(&vector)?;
            parameters.push(pgvector::to_bind_text(&vector)?);
        }
        let table = &self.search.query.table;
        let mut query = QueryBuilder::<Postgres>::new(format!(
            "INSERT INTO {table} AS existing (scope, id, revision, body, metadata, embedding) "
        ));
        query.push_values(
            documents.iter().zip(parameters),
            |mut row, (document, parameter)| {
                row.push_bind(scope)
                    .push_bind(&document.id)
                    .push_bind(document.revision)
                    .push_bind(&document.text)
                    .push_bind(&document.metadata)
                    .push_bind(parameter)
                    .push_unseparated("::text::vector");
            },
        );
        query.push(
            " ON CONFLICT (scope, id) DO UPDATE
                     SET revision = excluded.revision, body = excluded.body,
                         metadata = excluded.metadata, embedding = excluded.embedding
                     WHERE excluded.revision > existing.revision",
        );
        Ok(query.build().execute(&self.pool).await?.rows_affected())
    }

    /// Record a deletion even when the document hasn't been indexed yet.
    pub async fn delete(
        &self,
        scope: &str,
        id: &str,
        revision: i64,
    ) -> Result<bool, SemanticSearchError> {
        check_identity(scope, id, revision)?;
        let table = &self.search.query.table;
        let updated = sqlx::query(AssertSqlSafe(format!(
            "INSERT INTO {table} AS existing (scope, id, revision) VALUES ($1, $2, $3)
             ON CONFLICT (scope, id) DO UPDATE
             SET revision = excluded.revision, body = NULL, metadata = NULL, embedding = NULL
             WHERE excluded.revision > existing.revision"
        )))
        .bind(scope)
        .bind(id)
        .bind(revision)
        .execute(&self.pool)
        .await?;
        Ok(updated.rows_affected() == 1)
    }

    pub async fn document(
        &self,
        scope: &str,
        id: &str,
    ) -> Result<Option<SemanticDocument>, SemanticSearchError> {
        check_identity(scope, id, 0)?;
        let table = &self.search.query.table;
        let record = sqlx::query_as::<_, (String, i64, String, Value)>(AssertSqlSafe(format!(
            "SELECT id, revision, body, metadata FROM {table}
             WHERE scope = $1 AND id = $2 AND embedding IS NOT NULL"
        )))
        .bind(scope)
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(
            record.map(|(id, revision, text, metadata)| SemanticDocument {
                id,
                revision,
                text,
                metadata,
            }),
        )
    }

    pub async fn search(
        &self,
        scope: &str,
        text: &str,
        options: &SemanticOptions,
    ) -> Result<Vec<SemanticHit>, SemanticSearchError> {
        check_scope(scope)?;
        self.search.search(&self.pool, text, scope, options).await
    }

    /// Retrieve exact semantic candidates, load their visible document text,
    /// and send it to the explicitly chosen reranker. Applications should
    /// authorize the scope and approve that provider to receive the contents.
    pub async fn rerank<R: RerankProvider>(
        &self,
        scope: &str,
        text: &str,
        options: &SemanticOptions,
        reranker: &Reranker<R>,
        limit: usize,
    ) -> Result<Vec<SemanticRankedDocument>, SemanticSearchError> {
        let maximum = rf_ai::rerank::MAX_DOCUMENTS;
        if options.limit as usize > maximum || !(1..=maximum).contains(&limit) {
            return Err(SemanticSearchError::InvalidQuery(
                "reranking supports at most 128 candidates and results",
            ));
        }
        self.search.query.validate_options(scope, options)?;
        let vector = self.search.embed_query(text).await?;
        // Use one snapshot for nearest-neighbour selection and complete
        // documents. End the read transaction before any reranking HTTP call.
        let mut tx = self.pool.begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await?;
        let hits = self
            .search
            .query
            .search(&mut *tx, &vector, scope, options)
            .await?;
        let ids = hits.iter().map(|hit| hit.id.clone()).collect::<Vec<_>>();
        let table = &self.search.query.table;
        let rows = sqlx::query_as::<_, (String, i64, String, Value)>(AssertSqlSafe(format!(
            "SELECT id, revision, body, metadata FROM {table}
             WHERE scope = $1 AND id = ANY($2) AND embedding IS NOT NULL"
        )))
        .bind(scope)
        .bind(ids)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let mut documents: std::collections::HashMap<_, _> = rows
            .into_iter()
            .map(|(id, revision, text, metadata)| (id, (revision, text, metadata)))
            .collect();
        let candidates = hits
            .into_iter()
            .filter_map(|hit| {
                let (revision, text, metadata) = documents.remove(&hit.id)?;
                Some(RerankDocument {
                    id: hit.id,
                    text,
                    metadata: (revision, metadata, hit.distance),
                })
            })
            .collect::<Vec<_>>();
        Ok(reranker
            .rerank(text, &candidates, limit)
            .await?
            .into_iter()
            .map(|ranked| {
                let candidate = ranked.document;
                let (revision, metadata, embedding_distance) = &candidate.metadata;
                SemanticRankedDocument {
                    document: SemanticDocument {
                        id: candidate.id.clone(),
                        revision: *revision,
                        text: candidate.text.clone(),
                        metadata: metadata.clone(),
                    },
                    embedding_distance: *embedding_distance,
                    relevance_score: ranked.score,
                }
            })
            .collect())
    }

    /// Query using a planner-friendly ANN ordering, then stabilize ties among
    /// returned candidates. Approximate search can return fewer matches under
    /// selective filters. Use [Self::search] when exact ranking is required.
    pub async fn search_ann(
        &self,
        scope: &str,
        text: &str,
        options: &SemanticOptions,
        tuning: AnnTuning,
    ) -> Result<Vec<SemanticHit>, SemanticSearchError> {
        check_scope(scope)?;
        self.search.query.validate_options(scope, options)?;
        let settings = tuning.settings()?;
        let vector = self.search.embed_query(text).await?;
        let mut tx = self.pool.begin().await?;
        for (name, value) in settings {
            sqlx::query("SELECT set_config($1, $2, true)")
                .bind(name)
                .bind(value)
                .execute(&mut *tx)
                .await?;
        }
        let hits = self
            .search
            .query
            .search_ordered(&mut *tx, &vector, scope, options, true)
            .await?;
        tx.commit().await?;
        Ok(hits)
    }
}

fn check_scope(scope: &str) -> Result<(), SemanticSearchError> {
    if scope.trim().is_empty() {
        return Err(SemanticSearchError::InvalidQuery("scope is required"));
    }
    Ok(())
}

fn check_identity(scope: &str, id: &str, revision: i64) -> Result<(), SemanticSearchError> {
    check_scope(scope)?;
    if id.trim().is_empty() || revision < 0 {
        return Err(SemanticSearchError::InvalidQuery(
            "document ID and nonnegative revision are required",
        ));
    }
    Ok(())
}
