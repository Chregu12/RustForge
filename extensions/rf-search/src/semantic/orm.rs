use super::SemanticSearchError;
use crate::postgres_identifier::quote_identifier;
use rf_orm::{facade::QueryBuilder, DB};
use rf_vector::{pgvector, Vector};
use serde_json::Value;

type Result<T> = std::result::Result<T, SemanticSearchError>;

/// Cosine-distance predicates for the RustForge DB facade on PostgreSQL.
///
/// Apply authorization and tenant filters before executing the query. Each
/// method accepts a precomputed vector, including the result of
/// [`super::SemanticSearch::embed_query`]. Column names and aliases are
/// single PostgreSQL identifiers. Embeddings and thresholds are parameters.
///
/// ```no_run
/// use rf_orm::DB;
/// use rf_search::semantic::VectorQueryExt;
/// use rf_vector::Vector;
///
/// # async fn example(tenant: i64, embedding: &Vector) -> Result<(), Box<dyn std::error::Error>> {
/// let matches = DB::table("documents")
///     .select(&["id", "title"])
///     .where_eq("tenant_id", tenant)
///     .select_vector_distance("embedding", embedding, "distance")?
///     .where_vector_similar_to("embedding", embedding, 0.75)?
///     .order_by_asc("id")
///     .limit(10)
///     .get().await?;
/// # Ok(())
/// # }
/// ```
pub trait VectorQueryExt: Sized {
    /// Append a cosine distance to the projection under `alias`.
    fn select_vector_distance(self, column: &str, vector: &Vector, alias: &str) -> Result<Self>;

    /// Append nearest-first ordering. Put this before tie-breaker columns.
    fn order_by_vector_distance(self, column: &str, vector: &Vector) -> Result<Self>;

    /// Strict upper bound on cosine distance. Does not change ordering.
    fn where_vector_distance_less_than(
        self,
        column: &str,
        vector: &Vector,
        max_distance: f64,
    ) -> Result<Self>;

    /// Require at least the given cosine similarity in `0.0..=1.0` and
    /// append nearest-first ordering. An exact match passes a threshold of 1.
    fn where_vector_similar_to(
        self,
        column: &str,
        vector: &Vector,
        min_similarity: f64,
    ) -> Result<Self> {
        self.where_vector_similar_to_unordered(column, vector, min_similarity)?
            .order_by_vector_distance(column, vector)
    }

    /// Apply the same similarity filter while keeping the caller's ordering.
    fn where_vector_similar_to_unordered(
        self,
        column: &str,
        vector: &Vector,
        min_similarity: f64,
    ) -> Result<Self>;
}

fn cosine(column: &str, vector: &Vector) -> Result<(String, Value)> {
    if DB::driver_name() != "pgsql" {
        return Err(SemanticSearchError::InvalidQuery(
            "vector queries require PostgreSQL with pgvector",
        ));
    }
    let column = quote_identifier(column)?;
    let encoded = pgvector::to_bind_text(vector)?;
    if vector.as_slice().iter().all(|component| *component == 0.0) {
        return Err(SemanticSearchError::InvalidQuery(
            "cosine requires a nonzero embedding",
        ));
    }
    Ok((
        format!("{column} <=> ?::text::vector"),
        Value::String(encoded),
    ))
}

impl VectorQueryExt for QueryBuilder {
    fn select_vector_distance(self, column: &str, vector: &Vector, alias: &str) -> Result<Self> {
        let alias = quote_identifier(alias)?;
        let (expression, parameter) = cosine(column, vector)?;
        Ok(self.select_raw(format!("({expression}) AS {alias}"), vec![parameter]))
    }

    fn order_by_vector_distance(self, column: &str, vector: &Vector) -> Result<Self> {
        let (expression, parameter) = cosine(column, vector)?;
        Ok(self.order_by_raw(format!("{expression} ASC"), vec![parameter]))
    }

    fn where_vector_distance_less_than(
        self,
        column: &str,
        vector: &Vector,
        max_distance: f64,
    ) -> Result<Self> {
        if !(0.0..=2.0).contains(&max_distance) {
            return Err(SemanticSearchError::InvalidQuery(
                "cosine distance must be between 0 and 2",
            ));
        }
        let (expression, parameter) = cosine(column, vector)?;
        Ok(self.where_raw(
            format!("({expression}) < ?"),
            vec![parameter, max_distance.into()],
        ))
    }

    fn where_vector_similar_to_unordered(
        self,
        column: &str,
        vector: &Vector,
        min_similarity: f64,
    ) -> Result<Self> {
        if !(0.0..=1.0).contains(&min_similarity) {
            return Err(SemanticSearchError::InvalidQuery(
                "minimum similarity must be between 0 and 1",
            ));
        }
        let (expression, parameter) = cosine(column, vector)?;
        Ok(self.where_raw(
            format!("({expression}) <= ?"),
            vec![parameter, (1.0 - min_similarity).into()],
        ))
    }
}
