//! PostgreSQL Full-Text Search Driver
//!
//! Uses PostgreSQL's built-in full-text search capabilities with tsvector and tsquery.

use crate::driver::{Result, SearchError};

#[cfg(feature = "postgres")]
use crate::searchable::{SearchHit, SearchOptions, SearchResult, Searchable};
#[cfg(feature = "postgres")]
use crate::{driver::SearchDriver, postgres_identifier::quote_identifier};
#[cfg(feature = "postgres")]
use async_trait::async_trait;
#[cfg(feature = "postgres")]
use sqlx::{AssertSqlSafe, PgPool};
#[cfg(feature = "postgres")]
use std::time::Instant;

/// PostgreSQL full-text search driver
#[cfg(feature = "postgres")]
pub struct PostgresSearchDriver {
    pool: PgPool,
    language: String,
}

#[cfg(feature = "postgres")]
impl PostgresSearchDriver {
    /// Create a new PostgreSQL search driver
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            language: "english".to_string(),
        }
    }

    /// Choose a PostgreSQL text search configuration such as `english` or `simple`.
    pub fn with_language(pool: PgPool, language: impl Into<String>) -> Self {
        Self {
            pool,
            language: language.into(),
        }
    }

    fn expressions(&self, columns: &[&str]) -> Result<(String, String)> {
        quote_identifier(&self.language)?;
        if columns.is_empty() {
            return Err(SearchError::ConfigError("no searchable columns".into()));
        }
        let text = columns
            .iter()
            .map(|column| {
                quote_identifier(column).map(|column| format!("COALESCE({column}::text, '')"))
            })
            .collect::<Result<Vec<_>>>()?
            .join(" || ' ' || ");
        let config = format!("'{}'::regconfig", self.language);
        Ok((
            format!("to_tsvector({config}, {text})"),
            format!("plainto_tsquery({config}, $1)"),
        ))
    }

    /// Create a GIN expression index. Use exactly the searchable fields in model order.
    pub async fn create_fts_index(&self, table: &str, columns: Vec<&str>) -> Result<()> {
        let index = quote_identifier(&format!("{table}_fts_idx"))?;
        let table = quote_identifier(table)?;
        let (vector, _) = self.expressions(&columns)?;
        sqlx::query(AssertSqlSafe(format!(
            "CREATE INDEX IF NOT EXISTS {index} ON {table} USING GIN ({vector})"
        )))
        .execute(&self.pool)
        .await
        .map_err(|e| SearchError::IndexError(e.to_string()))?;
        Ok(())
    }

    /// Drop only the search index. All source records are preserved.
    pub async fn drop_fts_index(&self, table: &str) -> Result<()> {
        quote_identifier(table)?;
        let index = quote_identifier(&format!("{table}_fts_idx"))?;
        sqlx::query(AssertSqlSafe(format!("DROP INDEX IF EXISTS {index}")))
            .execute(&self.pool)
            .await
            .map_err(|e| SearchError::IndexError(e.to_string()))?;
        Ok(())
    }

    fn filters(options: &SearchOptions) -> Result<(String, Vec<&str>)> {
        let mut conditions = String::new();
        let mut values = Vec::new();
        for (name, value) in &options.filters {
            let field = quote_identifier(name)?;
            let position = values.len() + 2;
            conditions.push_str(&format!(" AND {field}::text = ${position}"));
            values.push(value.as_str());
        }
        for filter in &options.membership_filters {
            if filter.values.is_empty() {
                if !filter.negated {
                    conditions.push_str(" AND false");
                }
                continue;
            }
            let field = quote_identifier(&filter.field)?;
            let operator = if filter.negated { "NOT IN" } else { "IN" };
            let start = values.len() + 2;
            let parameters = (start..start + filter.values.len())
                .map(|position| format!("${position}"))
                .collect::<Vec<_>>()
                .join(", ");
            conditions.push_str(&format!(" AND {field}::text {operator} ({parameters})"));
            values.extend(filter.values.iter().map(String::as_str));
        }
        Ok((conditions, values))
    }

    /// Low-level count for application-defined columns, including filter columns.
    /// For request-supplied field names, use `search` to enforce the model's allowlist.
    pub async fn count_search_results(
        &self,
        table: &str,
        columns: Vec<&str>,
        query_text: &str,
        options: &SearchOptions,
    ) -> Result<i64> {
        let table = quote_identifier(table)?;
        let (vector, query) = self.expressions(&columns)?;
        let (filters, values) = Self::filters(options)?;
        let sql = format!("SELECT count(*) FROM {table} WHERE {vector} @@ {query}{filters}");
        let mut statement = sqlx::query_scalar(AssertSqlSafe(sql)).bind(query_text);
        for value in values {
            statement = statement.bind(value);
        }
        statement.fetch_one(&self.pool).await.map_err(search_error)
    }
}

#[cfg(feature = "postgres")]
fn search_error(error: sqlx::Error) -> SearchError {
    SearchError::SearchError(error.to_string())
}

#[cfg(feature = "postgres")]
#[async_trait]
impl SearchDriver for PostgresSearchDriver {
    // The expression index is maintained transactionally by PostgreSQL.
    // Model notifications must never write to the source table.
    async fn index<T: Searchable>(&self, _document: &T) -> Result<()> {
        Ok(())
    }
    async fn index_many<T: Searchable>(&self, _documents: Vec<&T>) -> Result<()> {
        Ok(())
    }
    async fn update<T: Searchable>(&self, document: &T) -> Result<()> {
        self.index(document).await
    }

    async fn search<T: Searchable>(
        &self,
        text: &str,
        options: Option<SearchOptions>,
    ) -> Result<SearchResult<T::Model>> {
        let start = Instant::now();
        let options = options.unwrap_or_default();
        options.validate_fields::<T>()?;
        if options.matches_no_documents() {
            return Ok(SearchResult::new(text.into()));
        }
        let limit = i64::try_from(options.limit)
            .map_err(|_| SearchError::InvalidQuery("limit too large".into()))?;
        let offset = i64::try_from(options.offset)
            .map_err(|_| SearchError::InvalidQuery("offset too large".into()))?;
        let table = quote_identifier(T::index_name())?;
        let columns = T::searchable_fields();
        let (vector, query) = self.expressions(&columns)?;
        let (filters, values) = Self::filters(&options)?;
        let mut projected = vec!["id"];
        projected.extend(&columns);
        projected.extend(T::filterable_fields());
        projected.extend(T::sortable_fields());
        projected.sort_unstable();
        projected.dedup();
        let projection = projected
            .into_iter()
            .map(|name| quote_identifier(name).map(|field| format!("src.{field}")))
            .collect::<Result<Vec<_>>>()?
            .join(", ");
        let ordering = match &options.sort {
            Some((name, asc)) => {
                let field = quote_identifier(name)?;
                let direction = if *asc { "ASC" } else { "DESC" };
                format!("src.{field} {direction}, ")
            }
            None => String::new(),
        };
        let limit_position = values.len() + 2;
        let offset_position = limit_position + 1;
        // Restrict the projection to explicitly declared model fields and id.
        // 2 is the score column. A deterministic tie-breaker stabilizes pagination.
        let sql = format!(
            "SELECT (SELECT row_to_json(doc)::text FROM (SELECT {projection}) doc),
                    ts_rank({vector}, {query})::double precision, count(*) OVER ()
               FROM {table} AS src
              WHERE {vector} @@ {query}{filters}
              ORDER BY {ordering}2 DESC, src.id
              LIMIT ${limit_position} OFFSET ${offset_position}"
        );
        let mut statement = sqlx::query_as::<_, (String, f64, i64)>(AssertSqlSafe(sql)).bind(text);
        for value in values {
            statement = statement.bind(value);
        }
        let rows = statement
            .bind(limit)
            .bind(offset)
            .fetch_all(&self.pool)
            .await
            .map_err(search_error)?;
        let total = match rows.first() {
            Some((_, _, n)) => *n,
            None if limit == 0 || offset != 0 => {
                self.count_search_results(T::index_name(), columns, text, &options)
                    .await?
            }
            None => 0,
        };
        let hits = rows
            .into_iter()
            .map(|(json, score, _)| {
                serde_json::from_str(&json)
                    .map(|doc| SearchHit::new(doc, score))
                    .map_err(|e| SearchError::SerializationError(e.to_string()))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(SearchResult {
            hits,
            total: usize::try_from(total)
                .map_err(|_| SearchError::SearchError("result count out of range".into()))?,
            query: text.into(),
            processing_time_ms: start.elapsed().as_millis() as u64,
            page: None,
            per_page: None,
        })
    }

    async fn delete<T: Searchable>(&self, id: &str) -> Result<()> {
        let table = quote_identifier(T::index_name())?;
        let sql = format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE id::text = $1)");
        let exists: bool = sqlx::query_scalar(AssertSqlSafe(sql))
            .bind(id)
            .fetch_one(&self.pool)
            .await
            .map_err(search_error)?;
        if exists {
            return Err(SearchError::IndexError(
                "PostgreSQL indexes live rows. Delete the model through the ORM first.".into(),
            ));
        }
        Ok(())
    }

    async fn clear_index<T: Searchable>(&self) -> Result<()> {
        Err(SearchError::IndexError(
            "PostgreSQL indexes live rows. Use drop_fts_index to remove the GIN index.".into(),
        ))
    }

    async fn count<T: Searchable>(&self) -> Result<usize> {
        let table = quote_identifier(T::index_name())?;
        let count: i64 = sqlx::query_scalar(AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
            .fetch_one(&self.pool)
            .await
            .map_err(search_error)?;
        usize::try_from(count).map_err(|_| SearchError::SearchError("count out of range".into()))
    }

    async fn health_check(&self) -> Result<()> {
        sqlx::query("SELECT 1")
            .fetch_one(&self.pool)
            .await
            .map_err(|e| SearchError::ConnectionError(e.to_string()))?;
        Ok(())
    }
}
#[cfg(not(feature = "postgres"))]
pub struct PostgresSearchDriver;

#[cfg(not(feature = "postgres"))]
impl PostgresSearchDriver {
    /// Stub implementation when postgres feature is not enabled
    /// Returns an error instead of panicking
    pub fn new(_pool: ()) -> Result<Self> {
        Err(SearchError::FeatureNotEnabled("postgres".to_string()))
    }

    /// Stub method for with_language
    pub fn with_language(_pool: (), _language: impl Into<String>) -> Result<Self> {
        Err(SearchError::FeatureNotEnabled("postgres".to_string()))
    }
}

#[cfg(all(test, feature = "postgres"))]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};
    use sqlx::postgres::PgPoolOptions;

    #[derive(Clone, Debug, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Article {
        id: i32,
        title: String,
        body: Option<String>,
        category: i32,
    }

    impl Searchable for Article {
        type Model = Self;
        fn search_id(&self) -> String {
            self.id.to_string()
        }
        fn searchable_fields() -> Vec<&'static str> {
            vec!["title", "body"]
        }
        fn to_searchable(&self) -> Self {
            self.clone()
        }
        fn index_name() -> &'static str {
            "rf_search_articles"
        }
        fn filterable_fields() -> Vec<&'static str> {
            vec!["category"]
        }
        fn sortable_fields() -> Vec<&'static str> {
            vec!["title"]
        }
    }

    #[test]
    fn filter_values_are_bound_and_identifiers_are_validated() {
        assert_eq!(
            PostgresSearchDriver::filters(&SearchOptions::new()).unwrap(),
            (String::new(), vec![])
        );
        let options = SearchOptions::new().filter("category", "Bob's");
        assert_eq!(
            PostgresSearchDriver::filters(&options).unwrap(),
            (" AND \"category\"::text = $2".into(), vec!["Bob's"])
        );
        for invalid in [
            "",
            "123",
            "category.name",
            "bad field",
            "bad'name",
            &"x".repeat(64),
        ] {
            assert!(quote_identifier(invalid).is_err());
        }
    }

    #[tokio::test]
    async fn rejects_unsupported_fields_and_invalid_configuration_before_io() {
        let pool = PgPoolOptions::new()
            .connect_lazy("postgres://localhost/unused")
            .unwrap();
        let driver = PostgresSearchDriver::new(pool.clone());
        assert_eq!(driver.language, "english");
        let bad = PostgresSearchDriver::with_language(pool, "not a config");
        assert!(matches!(
            bad.search::<Article>("rust", None).await,
            Err(SearchError::ConfigError(_))
        ));
        assert!(driver.expressions(&[]).is_err());
        for opts in [
            SearchOptions::new().filter("internal", "x"),
            SearchOptions::new().sort_by("internal", true),
        ] {
            assert!(matches!(
                driver.search::<Article>("rust", Some(opts)).await,
                Err(SearchError::InvalidQuery(_))
            ));
        }
        assert!(matches!(
            driver
                .count_search_results("articles", vec!["a.b"], "rust", &SearchOptions::new())
                .await,
            Err(SearchError::ConfigError(_))
        ));
    }

    #[tokio::test]
    #[ignore = "requires RF_SEARCH_TEST_POSTGRES_URL"]
    async fn postgres_search_returns_ranked_models_and_preserves_source_rows() {
        let url =
            std::env::var("RF_SEARCH_TEST_POSTGRES_URL").expect("set RF_SEARCH_TEST_POSTGRES_URL");
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .unwrap();
        let driver = PostgresSearchDriver::new(pool.clone());
        driver.health_check().await.unwrap();
        // A single session and a temporary table isolate this fixture from other suites.
        sqlx::query("CREATE TEMP TABLE rf_search_articles (
            id int PRIMARY KEY, title text NOT NULL, body text, category int, internal text DEFAULT 'not projected'
        )").execute(&pool).await.unwrap();
        driver
            .create_fts_index(Article::index_name(), Article::searchable_fields())
            .await
            .unwrap();
        sqlx::query("INSERT INTO rf_search_articles(id,title,body,category) VALUES
            (1,'Rust tutorial',NULL,7), (2,'Advanced Rust','Rust',7), (3,'More','Rust',9), (4,'Other','Text',7)")
            .execute(&pool).await.unwrap();

        let matches = driver.search::<Article>("rust", None).await.unwrap();
        assert_eq!(matches.total, 3);
        assert_eq!(matches.hits.len(), 3);
        assert!(matches.hits[0].score > 0.0);
        assert!(matches.hits.windows(2).all(|w| w[0].score >= w[1].score));
        let options = SearchOptions::new()
            .filter("category", "7")
            .sort_by("title", true)
            .limit(1);
        let page = driver
            .search::<Article>("rust", Some(options.clone().offset(1)))
            .await
            .unwrap();
        assert_eq!(page.total, 2);
        assert_eq!(page.hits.len(), 1);
        let first = &page.hits[0].document;
        assert_eq!(first.id, 1);
        assert_eq!(first.title, "Rust tutorial");
        assert_eq!(first.body, None);
        for outside in [options.clone().offset(2), options.limit(0)] {
            let page = driver
                .search::<Article>("rust", Some(outside))
                .await
                .unwrap();
            assert_eq!(page.total, 2);
            assert!(page.hits.is_empty());
        }
        let membership = SearchOptions::new()
            .where_in("category", ["7", "9", "7') OR TRUE --"])
            .where_not_in("category", ["9"])
            .offset(1)
            .limit(1);
        let filtered = driver
            .search::<Article>("rust", Some(membership))
            .await
            .unwrap();
        assert_eq!(filtered.total, 2);
        assert_eq!(filtered.hits.len(), 1);
        assert_eq!(filtered.hits[0].document.category, 7);
        let quoted = SearchOptions::new().filter("category", "7's");
        assert_eq!(
            driver
                .search::<Article>("rust", Some(quoted))
                .await
                .unwrap()
                .total,
            0
        );
        driver.update(first).await.unwrap();
        assert!(driver.delete::<Article>("1").await.is_err());
        driver.delete::<Article>("100").await.unwrap();
        assert!(driver.clear_index::<Article>().await.is_err());
        assert_eq!(driver.count::<Article>().await.unwrap(), 4);
        driver.drop_fts_index(Article::index_name()).await.unwrap();
        assert_eq!(driver.count::<Article>().await.unwrap(), 4);
        pool.close().await;
    }
}
