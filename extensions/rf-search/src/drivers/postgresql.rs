//! PostgreSQL Full-Text Search Driver
//!
//! Uses PostgreSQL's built-in full-text search capabilities with tsvector and tsquery.

use crate::driver::{Result, SearchError};

#[cfg(feature = "postgres")]
use crate::driver::SearchDriver;
#[cfg(feature = "postgres")]
use crate::searchable::{SearchHit, SearchOptions, SearchResult, Searchable};
#[cfg(feature = "postgres")]
use async_trait::async_trait;
#[cfg(feature = "postgres")]
use serde::de::DeserializeOwned;
#[cfg(feature = "postgres")]
use sqlx::{types::Json, PgPool, Postgres, QueryBuilder, Row};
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

    /// Keep identifier interpolation confined to single ASCII SQL identifiers.
    fn identifier(name: &str) -> Result<String> {
        if name.is_empty()
            || name.len() > 63
            || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
        {
            return Err(SearchError::ConfigError(format!(
                "Invalid PostgreSQL identifier: {name}"
            )));
        }
        // Preserve PostgreSQL's lowercase folding of previously unquoted names.
        Ok(format!(r#""{}""#, name.to_ascii_lowercase()))
    }

    fn columns(columns: &[&str]) -> Result<Vec<String>> {
        if columns.is_empty() {
            return Err(SearchError::InvalidQuery(
                "At least one search column is required".into(),
            ));
        }
        columns.iter().map(|name| Self::identifier(name)).collect()
    }

    fn search_columns(columns: &[&str]) -> Result<String> {
        Ok(Self::columns(columns)?
            .into_iter()
            .map(|column| format!("search_row.{column}"))
            .collect::<Vec<_>>()
            .join(" || ' ' || "))
    }

    fn index_name(table: &str) -> Result<String> {
        Self::identifier(&format!("{table}_fts_idx"))
    }

    /// Create a driver with a custom language configuration
    pub fn with_language(pool: PgPool, language: impl Into<String>) -> Self {
        Self {
            pool,
            language: language.into(),
        }
    }

    /// Create a GIN index for full-text search on a table
    ///
    /// This creates a GIN (Generalized Inverted Index) which is optimized for full-text search.
    ///
    /// # Example
    ///
    /// ```ignore
    /// driver.create_fts_index("posts", vec!["title", "content"]).await?;
    /// ```
    pub async fn create_fts_index(&self, table: &str, columns: Vec<&str>) -> Result<()> {
        let index_name = Self::index_name(table)?;
        let table = Self::identifier(table)?;
        let columns = Self::columns(&columns)?.join(" || ' ' || ");
        // An index expression cannot contain a bind parameter. Allow only plain
        // configuration names (optionally schema-qualified) inside the literal.
        if let Some((schema, name)) = self.language.split_once('.') {
            Self::identifier(schema)?;
            Self::identifier(name)?;
        } else {
            Self::identifier(&self.language)?;
        }
        let mut query = QueryBuilder::<Postgres>::new("CREATE INDEX IF NOT EXISTS ");
        query
            .push(index_name)
            .push(" ON ")
            .push(table)
            .push(" USING GIN(to_tsvector('")
            .push(&self.language)
            .push("'::regconfig, ")
            .push(columns)
            .push("))");
        query
            .build()
            .execute(&self.pool)
            .await
            .map_err(|e| SearchError::IndexError(e.to_string()))?;
        Ok(())
    }

    /// Drop the full-text search index.
    pub async fn drop_fts_index(&self, table: &str) -> Result<()> {
        // Validate the original table as well as the generated index name.
        Self::identifier(table)?;
        let mut query = QueryBuilder::<Postgres>::new("DROP INDEX IF EXISTS ");
        query.push(Self::index_name(table)?);
        query
            .build()
            .execute(&self.pool)
            .await
            .map_err(|e| SearchError::IndexError(e.to_string()))?;
        Ok(())
    }

    fn push_search_predicate(
        &self,
        query: &mut QueryBuilder<Postgres>,
        columns: &str,
        text: &str,
        options: &SearchOptions,
    ) -> Result<()> {
        query
            .push(" WHERE to_tsvector(")
            .push_bind(self.language.as_str())
            .push("::text::regconfig, ")
            .push(columns)
            .push(") @@ plainto_tsquery(")
            .push_bind(self.language.as_str())
            .push("::text::regconfig, ")
            .push_bind(text)
            .push(")");
        for (field, value) in &options.filters {
            query
                .push(" AND search_row.")
                .push(Self::identifier(field)?)
                .push(" = ")
                .push_bind(value.as_str());
        }
        Ok(())
    }

    /// Count total matching documents for a query.
    pub async fn count_search_results(
        &self,
        table: &str,
        columns: Vec<&str>,
        query_text: &str,
        options: &SearchOptions,
    ) -> Result<i64> {
        let table = Self::identifier(table)?;
        let columns = Self::search_columns(&columns)?;
        self.count_matching(&table, &columns, query_text, options)
            .await
    }

    async fn count_matching(
        &self,
        table: &str,
        columns: &str,
        text: &str,
        options: &SearchOptions,
    ) -> Result<i64> {
        let mut query = QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM ");
        query.push(table).push(" AS search_row");
        self.push_search_predicate(&mut query, columns, text, options)?;
        query
            .build_query_scalar()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| SearchError::SearchError(e.to_string()))
    }

    /// Execute a full-text search query.
    async fn execute_search<T: DeserializeOwned>(
        &self,
        table: &str,
        columns: Vec<&str>,
        query: &str,
        options: SearchOptions,
    ) -> Result<SearchResult<T>> {
        let start = Instant::now();
        let table = Self::identifier(table)?;
        let searchable_columns = Self::search_columns(&columns)?;
        let order_by = options
            .sort
            .as_ref()
            .map(|(field, ascending)| {
                let field = Self::identifier(field).map_err(|_| {
                    SearchError::InvalidQuery(format!("Invalid sort field: {field}"))
                })?;
                Ok::<_, SearchError>((field, if *ascending { " ASC" } else { " DESC" }))
            })
            .transpose()?;

        let limit = i64::try_from(options.limit).map_err(|_| {
            SearchError::InvalidQuery("Search limit exceeds PostgreSQL's range".into())
        })?;
        let offset = i64::try_from(options.offset).map_err(|_| {
            SearchError::InvalidQuery("Search offset exceeds PostgreSQL's range".into())
        })?;

        // Count and page from the same snapshot. The left join retains the count
        // even when no rows fit on the requested page.
        let mut search = QueryBuilder::<Postgres>::new(
            "SELECT matches.total, page.document, page.score FROM (SELECT COUNT(*) AS total FROM ",
        );
        search.push(&table).push(" AS search_row");
        self.push_search_predicate(&mut search, &searchable_columns, query, &options)?;
        search
            .push(") AS matches LEFT JOIN LATERAL (SELECT to_jsonb(search_row) AS document, ts_rank(to_tsvector(")
            .push_bind(self.language.as_str())
            .push("::text::regconfig, ")
            .push(&searchable_columns)
            .push("), plainto_tsquery(")
            .push_bind(self.language.as_str())
            .push("::text::regconfig, ")
            .push_bind(query)
            .push("))::double precision AS score, search_row.id AS document_id");
        if let Some((field, _)) = &order_by {
            search
                .push(", search_row.")
                .push(field)
                .push(" AS sort_value");
        }
        search.push(" FROM ").push(&table).push(" AS search_row");
        self.push_search_predicate(&mut search, &searchable_columns, query, &options)?;
        search.push(" ORDER BY ");
        if let Some((_, direction)) = &order_by {
            search.push("sort_value").push(direction).push(", ");
        }
        search
            .push("score DESC, document_id LIMIT ")
            .push_bind(limit)
            .push(" OFFSET ")
            .push_bind(offset)
            .push(") AS page ON TRUE ORDER BY ");
        if let Some((_, direction)) = &order_by {
            search.push("page.sort_value").push(direction).push(", ");
        }
        search.push("page.score DESC, page.document_id");
        let rows = search
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| SearchError::SearchError(e.to_string()))?;

        let mut result = SearchResult::new(query.to_owned())
            .with_pagination(options.offset / options.limit.max(1), options.limit);
        for row in rows {
            let total: i64 = row
                .try_get("total")
                .map_err(|e| SearchError::SearchError(e.to_string()))?;
            result.total =
                usize::try_from(total).map_err(|e| SearchError::SearchError(e.to_string()))?;
            if let Some(Json(document)) = row
                .try_get::<Option<Json<T>>, _>("document")
                .map_err(|e| SearchError::SearchError(e.to_string()))?
            {
                let score = row
                    .try_get("score")
                    .map_err(|e| SearchError::SearchError(e.to_string()))?;
                result.hits.push(SearchHit::new(document, score));
            }
        }
        Ok(result.with_processing_time(start.elapsed().as_millis() as u64))
    }
}

#[cfg(feature = "postgres")]
#[async_trait]
impl SearchDriver for PostgresSearchDriver {
    async fn index<T: Searchable>(&self, _document: &T) -> Result<()> {
        // PostgreSQL FTS is automatic when data is inserted into the table
        // The index is updated automatically via triggers or application logic
        // This is a no-op for PostgreSQL as indexing happens at insert/update time
        Ok(())
    }

    async fn index_many<T: Searchable>(&self, _documents: Vec<&T>) -> Result<()> {
        // Same as index() - PostgreSQL handles this automatically
        Ok(())
    }

    async fn search<T: Searchable>(
        &self,
        query: &str,
        options: Option<SearchOptions>,
    ) -> Result<SearchResult<T::Model>> {
        let table = T::index_name();
        let columns = T::searchable_fields();
        let opts = options.unwrap_or_else(SearchOptions::new);

        self.execute_search(table, columns, query, opts).await
    }

    async fn delete<T: Searchable>(&self, id: &str) -> Result<()> {
        let table = T::index_name();
        let mut query = QueryBuilder::<Postgres>::new("DELETE FROM ");
        query
            .push(Self::identifier(table)?)
            .push(" WHERE id = ")
            .push_bind(id);
        query
            .build()
            .execute(&self.pool)
            .await
            .map_err(|e| SearchError::SearchError(e.to_string()))?;

        Ok(())
    }

    async fn clear_index<T: Searchable>(&self) -> Result<()> {
        let table = T::index_name();
        let mut query = QueryBuilder::<Postgres>::new("TRUNCATE TABLE ");
        query.push(Self::identifier(table)?);
        query
            .build()
            .execute(&self.pool)
            .await
            .map_err(|e| SearchError::IndexError(e.to_string()))?;

        Ok(())
    }

    async fn count<T: Searchable>(&self) -> Result<usize> {
        let table = T::index_name();
        let mut query = QueryBuilder::<Postgres>::new("SELECT COUNT(*) FROM ");
        query.push(Self::identifier(table)?);
        let count: i64 = query
            .build_query_scalar()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| SearchError::SearchError(e.to_string()))?;

        Ok(count as usize)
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

#[cfg(test)]
#[cfg(feature = "postgres")]
mod tests {
    use super::*;

    struct TestDocument;

    #[derive(serde::Serialize, serde::Deserialize)]
    struct TestHit {
        id: String,
        title: String,
        content: String,
        priority: i32,
    }

    impl Searchable for TestDocument {
        type Model = TestHit;

        fn searchable_fields() -> Vec<&'static str> {
            vec!["title", "content"]
        }

        fn to_searchable(&self) -> Self::Model {
            unreachable!("PostgreSQL loads documents from table rows")
        }

        fn search_id(&self) -> String {
            String::new()
        }

        fn index_name() -> &'static str {
            "search_test"
        }
    }

    #[tokio::test]
    async fn rejects_untrusted_identifiers_before_contacting_postgres() {
        let pool = PgPool::connect_lazy("postgres://localhost/unused").unwrap();
        let driver = PostgresSearchDriver::new(pool.clone());
        let options = SearchOptions::new();
        for name in ["", "posts; DROP TABLE posts", "public.posts", "bad\"name"] {
            assert!(driver
                .count_search_results(name, vec!["title"], "text", &options)
                .await
                .is_err());
            assert!(driver
                .count_search_results("posts", vec![name], "text", &options)
                .await
                .is_err());
        }
        let filter = SearchOptions::new().filter("bad field", "value");
        assert!(matches!(
            driver
                .count_search_results("posts", vec!["title"], "text", &filter)
                .await,
            Err(SearchError::ConfigError(_))
        ));
        let sort = SearchOptions::new().sort_by("title; --", false);
        assert!(matches!(
            driver.search::<TestDocument>("text", Some(sort)).await,
            Err(SearchError::InvalidQuery(_))
        ));
        let language = PostgresSearchDriver::with_language(pool, "english'); --");
        assert!(matches!(
            language.create_fts_index("posts", vec!["title"]).await,
            Err(SearchError::ConfigError(_))
        ));
    }

    #[tokio::test]
    #[ignore = "requires a disposable PostgreSQL database in RF_SEARCH_TEST_POSTGRES_URL"]
    async fn postgres_executes_index_and_bound_search_queries() {
        let url = std::env::var("RF_SEARCH_TEST_POSTGRES_URL")
            .expect("disposable PostgreSQL URL required");
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .unwrap();
        let driver = PostgresSearchDriver::with_language(pool.clone(), "pg_catalog.english");
        driver.health_check().await.unwrap();
        sqlx::query("CREATE TEMP TABLE search_test (id TEXT PRIMARY KEY, title TEXT NOT NULL, content TEXT NOT NULL, category TEXT NOT NULL, priority INTEGER NOT NULL)")
            .execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO search_test VALUES ($1, 'Report', 'Quarterly results', $1, 10), ('2', 'Report', 'Year-end results', 'other', 20)")
            .bind("team' OR '1'='1").execute(&pool).await.unwrap();
        driver
            .create_fts_index("search_test", vec!["title", "content"])
            .await
            .unwrap();
        let mut options = SearchOptions::new();
        options
            .filters
            .insert("category".into(), "team' OR '1'='1".into());
        options.sort = Some(("title".into(), false));
        assert_eq!(
            driver
                .count_search_results("search_test", vec!["title", "content"], "report", &options)
                .await
                .unwrap(),
            1
        );
        let result = driver
            .search::<TestDocument>("report", Some(options))
            .await
            .unwrap();
        assert_eq!(result.total, 1);
        let [hit] = &result.hits[..] else {
            panic!("expected exactly one hit")
        };
        assert_eq!(hit.document.id, "team' OR '1'='1");
        assert_eq!(hit.document.title, "Report");
        assert_eq!(hit.document.content, "Quarterly results");
        assert_eq!(hit.document.priority, 10);
        assert!(hit.score > 0.0);
        assert_eq!(result.page, Some(0));
        assert!(!result.has_more_pages());

        let default_page = driver.search::<TestDocument>("report", None).await.unwrap();
        assert_eq!(default_page.total, 2);
        assert_eq!(default_page.hits.len(), 2);
        assert_eq!(default_page.per_page, Some(10));

        for (page, expected_id) in [(0, Some("2")), (1, Some("team' OR '1'='1")), (2, None)] {
            let opts = SearchOptions::new()
                .page(page, 1)
                .sort_by("priority", false);
            let result = driver
                .search::<TestDocument>("report", Some(opts))
                .await
                .unwrap();
            assert_eq!(result.total, 2);
            assert_eq!(result.page, Some(page));
            assert_eq!(result.per_page, Some(1));
            assert_eq!(result.has_more_pages(), page == 0);
            assert_eq!(result.hits.len(), usize::from(expected_id.is_some()));
            assert_eq!(
                result.hits.first().map(|hit| hit.document.id.as_str()),
                expected_id
            );
        }

        let zero_limit = driver
            .search::<TestDocument>("report", Some(SearchOptions::new().limit(0)))
            .await
            .unwrap();
        assert_eq!(zero_limit.total, 2);
        assert!(zero_limit.hits.is_empty());
        assert!(!zero_limit.has_more_pages());

        let invalid_model = driver
            .execute_search::<String>(
                "search_test",
                TestDocument::searchable_fields(),
                "report",
                SearchOptions::new(),
            )
            .await;
        assert!(matches!(invalid_model, Err(SearchError::SearchError(_))));

        let unmatched = driver
            .search::<TestDocument>("unmatched", None)
            .await
            .unwrap();
        assert_eq!(unmatched.total, 0);
        assert!(unmatched.hits.is_empty());

        assert_eq!(driver.count::<TestDocument>().await.unwrap(), 2);
        driver
            .delete::<TestDocument>("team' OR '1'='1")
            .await
            .unwrap();
        assert_eq!(driver.count::<TestDocument>().await.unwrap(), 1);
        driver.clear_index::<TestDocument>().await.unwrap();
        assert_eq!(driver.count::<TestDocument>().await.unwrap(), 0);
        driver.drop_fts_index("search_test").await.unwrap();
    }
}
