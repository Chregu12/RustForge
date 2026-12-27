//! Scoped semantic search over an application table or view with pgvector.
//!
//! Build a reusable [`PgVectorQuery`], then use [`SemanticSearch`] with an
//! embedding provider or pass an existing embedding directly to the query.
//!
//! ```no_run
//! use rf_ai::EmbeddingProvider;
//! use rf_search::semantic::{PgVectorQuery, SemanticOptions, SemanticSearch, SemanticSearchError};
//! use sqlx::PgPool;
//!
//! # async fn example(
//! #     pool: &PgPool, provider: impl EmbeddingProvider, workspace: &str, question: &str
//! # ) -> Result<(), SemanticSearchError> {
//! let query = PgVectorQuery::new("public.documents", "id", "embedding", "workspace_id", 1536)?
//!     .with_filter_columns(&["category"])?;
//! let search = SemanticSearch::new(query, provider);
//! let mut options = SemanticOptions::new(10).with_filter("category", "manual");
//! options.max_distance = Some(0.4);
//! let hits = search.search(pool, question, workspace, &options).await?;
//! # Ok(())
//! # }
//! ```

use std::collections::BTreeMap;

use rf_ai::{AiError, EmbeddingProvider};
use rf_vector::{
    pgvector::{self, BindVectorError},
    Vector,
};
use sqlx::{PgExecutor, Postgres, QueryBuilder};
use thiserror::Error;

use crate::{postgres_identifier::quote_identifier, SearchError};

pub use rf_vector::DistanceMetric;

mod index;
pub use index::{AnnIndex, AnnTuning, SemanticDocument, SemanticIndex, SemanticRankedDocument};

#[cfg(feature = "semantic-orm")]
mod orm;
#[cfg(feature = "semantic-orm")]
pub use orm::VectorQueryExt;

/// Errors encountered while embedding text or querying pgvector.
#[derive(Debug, Error)]
pub enum SemanticSearchError {
    /// The PostgreSQL table configuration is invalid.
    #[error(transparent)]
    Configuration(#[from] SearchError),
    /// The request has invalid search options.
    #[error("invalid semantic search: {0}")]
    InvalidQuery(&'static str),
    /// The embedding provider failed.
    #[error("embedding provider failed")]
    Provider(#[from] AiError),
    /// The explicit reranker failed to score the authorized candidates.
    #[error("semantic candidate reranking failed")]
    Rerank(#[from] rf_ai::RerankError),
    /// Exactly one embedding is required for one input.
    #[error("expected one embedding, received {0}")]
    EmbeddingCount(usize),
    /// A precomputed or provider-generated embedding does not match the table.
    #[error("expected an embedding with {expected} dimensions, received {actual}")]
    Dimensions { expected: usize, actual: usize },
    /// pgvector cannot encode the embedding.
    #[error(transparent)]
    InvalidVector(#[from] BindVectorError),
    /// PostgreSQL failed to execute the query.
    #[error("semantic search database query failed")]
    Database(#[from] sqlx::Error),
}

/// A matching row key and the distance reported by pgvector.
#[derive(Debug, Clone, PartialEq)]
pub struct SemanticHit {
    /// The row's key as text. The application can use it to load the matching document.
    pub id: String,
    /// Lower values rank first. Cosine uses `1 - similarity`, Euclidean uses
    /// L2 distance, and dot product uses the negative inner product.
    pub distance: f64,
}

/// Options applied within the required search scope.
#[derive(Debug, Clone)]
pub struct SemanticOptions {
    /// Maximum number of results. Must be positive.
    pub limit: u32,
    /// Metric used for ordering and the optional distance cutoff.
    pub metric: DistanceMetric,
    /// Inclusive distance upper bound. Must be finite when present.
    pub max_distance: Option<f64>,
    filters: BTreeMap<String, String>,
}

impl Default for SemanticOptions {
    fn default() -> Self {
        Self {
            limit: 10,
            metric: DistanceMetric::Cosine,
            max_distance: None,
            filters: BTreeMap::new(),
        }
    }
}

impl SemanticOptions {
    /// Create a cosine query with the given result limit.
    pub fn new(limit: u32) -> Self {
        Self {
            limit,
            ..Self::default()
        }
    }

    /// Set an equality filter on an application-allowlisted text column.
    /// Repeated calls for the same column replace its previous value.
    pub fn with_filter(mut self, column: impl Into<String>, value: impl Into<String>) -> Self {
        self.filters.insert(column.into(), value.into());
        self
    }
}

/// Scoped nearest-neighbour queries against an application-owned pgvector column.
///
/// The table or view must expose a unique, non-null key, a `text` or `varchar`
/// scope column, and an embedding column declared as `vector(dimensions)`.
/// pgvector's type and operators must be visible on the connection search path.
#[derive(Debug, Clone)]
pub struct PgVectorQuery {
    table: String,
    id_column: String,
    embedding_column: String,
    scope_column: String,
    dimensions: usize,
    filter_columns: BTreeMap<String, String>,
}

impl PgVectorQuery {
    /// Configure the application table. A name can include one schema qualifier.
    ///
    /// Set identifiers from application configuration. ASCII letters, digits
    /// and underscores are accepted with a non-digit first character.
    pub fn new(
        table: &str,
        id_column: &str,
        embedding_column: &str,
        scope_column: &str,
        dimensions: usize,
    ) -> Result<Self, SemanticSearchError> {
        if !(1..=pgvector::MAX_DIMENSIONS).contains(&dimensions) {
            return Err(SearchError::ConfigError(format!(
                "vector dimensions must be in 1..={}",
                pgvector::MAX_DIMENSIONS
            ))
            .into());
        }
        let table = match table.split_once('.') {
            Some((schema, table)) => {
                format!("{}.{}", quote_identifier(schema)?, quote_identifier(table)?)
            }
            None => quote_identifier(table)?,
        };
        Ok(Self {
            table,
            id_column: quote_identifier(id_column)?,
            embedding_column: quote_identifier(embedding_column)?,
            scope_column: quote_identifier(scope_column)?,
            dimensions,
            filter_columns: BTreeMap::new(),
        })
    }

    /// Allow additional equality filters on application-owned `text` or
    /// `varchar` columns. The scope predicate is always applied separately.
    pub fn with_filter_columns(mut self, columns: &[&str]) -> Result<Self, SemanticSearchError> {
        for &column in columns {
            self.filter_columns
                .insert(column.to_owned(), quote_identifier(column)?);
        }
        Ok(self)
    }

    /// Search with a precomputed embedding. An executor can be a pool, a
    /// connection, or `&mut *transaction` to use the caller's transaction.
    ///
    /// Supply `scope` from the application's authorized account or context.
    /// Missing and non-finite row distances are excluded. Equal distances
    /// are ordered by row key.
    pub async fn search<'c>(
        &self,
        executor: impl PgExecutor<'c>,
        embedding: &Vector,
        scope: &str,
        options: &SemanticOptions,
    ) -> Result<Vec<SemanticHit>, SemanticSearchError> {
        self.validate_options(scope, options)?;
        self.search_validated(executor, embedding, scope, options)
            .await
    }

    fn validate_options(
        &self,
        scope: &str,
        options: &SemanticOptions,
    ) -> Result<(), SemanticSearchError> {
        if scope.is_empty() {
            return Err(SemanticSearchError::InvalidQuery("scope is required"));
        }
        if options.limit == 0 {
            return Err(SemanticSearchError::InvalidQuery(
                "result limit must be positive",
            ));
        }
        if options
            .max_distance
            .is_some_and(|distance| !distance.is_finite())
        {
            return Err(SemanticSearchError::InvalidQuery(
                "maximum distance must be finite",
            ));
        }
        if options
            .filters
            .keys()
            .any(|column| !self.filter_columns.contains_key(column))
        {
            return Err(SemanticSearchError::InvalidQuery(
                "filter column is not allowlisted",
            ));
        }
        Ok(())
    }

    fn validate_dimensions(&self, embedding: &Vector) -> Result<(), SemanticSearchError> {
        if embedding.dimension() != self.dimensions {
            return Err(SemanticSearchError::Dimensions {
                expected: self.dimensions,
                actual: embedding.dimension(),
            });
        }
        Ok(())
    }

    async fn search_validated<'c>(
        &self,
        executor: impl PgExecutor<'c>,
        embedding: &Vector,
        scope: &str,
        options: &SemanticOptions,
    ) -> Result<Vec<SemanticHit>, SemanticSearchError> {
        self.search_ordered(executor, embedding, scope, options, false)
            .await
    }

    async fn search_ordered<'c>(
        &self,
        executor: impl PgExecutor<'c>,
        embedding: &Vector,
        scope: &str,
        options: &SemanticOptions,
        approximate: bool,
    ) -> Result<Vec<SemanticHit>, SemanticSearchError> {
        self.validate_dimensions(embedding)?;
        if options.metric == DistanceMetric::Cosine
            && embedding.as_slice().iter().all(|value| *value == 0.0)
        {
            return Err(SemanticSearchError::InvalidQuery(
                "cosine requires a nonzero embedding",
            ));
        }
        let parameter = pgvector::to_bind_text(embedding)?;

        // Identifiers are validated and quoted at configuration time. The
        // metric provides a fixed operator. All data enters through binds.
        let id = &self.id_column;
        let table = &self.table;
        let column = &self.embedding_column;
        let scope_column = &self.scope_column;
        let operator = pgvector::operator(options.metric);
        let distance = format!("src.{column} {operator} $1::text::vector");
        let mut query = QueryBuilder::<Postgres>::new(String::new());
        if approximate {
            query.push("WITH candidates AS MATERIALIZED (");
        }
        query.push(format_args!(
            "SELECT src.{id}::text AS id, src.{column} {operator} "
        ));
        query
            .push_bind(parameter)
            .push(format_args!(
                "::text::vector AS distance FROM {table} AS src WHERE src.{scope_column} = "
            ))
            .push_bind(scope)
            .push(format_args!(" AND abs({distance}) < 'Infinity'::float8"));
        for (filter, value) in &options.filters {
            let column = &self.filter_columns[filter];
            query
                .push(format_args!(" AND src.{column} = "))
                .push_bind(value);
        }
        if let Some(max_distance) = options.max_distance {
            query
                .push(format_args!(" AND ({distance}) <= "))
                .push_bind(max_distance);
        }
        if approximate {
            query.push(" ORDER BY distance");
        } else {
            // Adding zero prevents an ANN access path from changing the
            // results of an exact query if that table has a pgvector index.
            query.push(format_args!(
                " ORDER BY ({distance}) + 0.0::float8, src.{id}"
            ));
        }
        query.push(" LIMIT ").push_bind(i64::from(options.limit));
        if approximate {
            query.push(") SELECT id, distance FROM candidates ORDER BY distance, id");
        }

        let rows = query
            .build_query_as::<(String, f64)>()
            .fetch_all(executor)
            .await?;
        Ok(rows
            .into_iter()
            .map(|(id, distance)| SemanticHit { id, distance })
            .collect())
    }
}

/// A text-to-ranked-results facade using an application-selected provider.
///
/// Call [`Self::embed_query`] before opening a database transaction if its
/// lifecycle should exclude the provider request.
pub struct SemanticSearch<P> {
    query: PgVectorQuery,
    provider: P,
}

impl<P: EmbeddingProvider> SemanticSearch<P> {
    /// Connect a configured vector query with a provider.
    pub fn new(query: PgVectorQuery, provider: P) -> Self {
        Self { query, provider }
    }

    /// Embed one text query. The vector can be reused with [`PgVectorQuery::search`].
    pub async fn embed_query(&self, text: &str) -> Result<Vector, SemanticSearchError> {
        if text.trim().is_empty() {
            return Err(SemanticSearchError::InvalidQuery("query text is empty"));
        }
        let mut embeddings = self.provider.embed(&[text.to_owned()]).await?;
        if embeddings.len() != 1 {
            return Err(SemanticSearchError::EmbeddingCount(embeddings.len()));
        }
        let vector = Vector::new(embeddings.remove(0));
        self.query.validate_dimensions(&vector)?;
        pgvector::validate_vector(&vector)?;
        Ok(vector)
    }

    /// Embed text and return the nearest rows within the authorized scope.
    pub async fn search<'c>(
        &self,
        executor: impl PgExecutor<'c>,
        text: &str,
        scope: &str,
        options: &SemanticOptions,
    ) -> Result<Vec<SemanticHit>, SemanticSearchError> {
        self.query.validate_options(scope, options)?;
        let embedding = self.embed_query(text).await?;
        self.query
            .search_validated(executor, &embedding, scope, options)
            .await
    }
}
