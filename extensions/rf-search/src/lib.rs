//! # rf-search: Full-Text Search for RustForge
//!
//! Full-text search with interchangeable backend drivers.
//!
//! ## Features
//!
//! - **Multiple Drivers**: In-memory, PostgreSQL FTS, Meilisearch
//! - **Semantic Search**: Embed text and rank PostgreSQL rows with pgvector (feature `semantic`).
//! - **Searchable Trait**: Simple trait for making models searchable
//! - **Flexible Queries**: Filters, sorting, pagination, highlighting
//! - **Type-Safe**: Full Rust type safety with generics
//! - **Async**: Built on async/await
//!
//! ## Quick Start
//!
//! ```rust
//! use rf_search::{Searchable, SearchDriver, drivers::InMemoryDriver};
//! use serde::{Serialize, Deserialize};
//! use async_trait::async_trait;
//!
//! #[derive(Clone, Serialize, Deserialize)]
//! struct Article {
//!     id: String,
//!     title: String,
//!     content: String,
//! }
//!
//! #[async_trait]
//! impl Searchable for Article {
//!     type Model = Article;
//!
//!     fn searchable_fields() -> Vec<&'static str> {
//!         vec!["title", "content"]
//!     }
//!
//!     fn to_searchable(&self) -> Self::Model {
//!         self.clone()
//!     }
//!
//!     fn search_id(&self) -> String {
//!         self.id.clone()
//!     }
//!
//!     fn index_name() -> &'static str {
//!         "articles"
//!     }
//! }
//!
//! # #[tokio::main]
//! # async fn main() -> rf_search::Result<()> {
//! let driver = InMemoryDriver::new();
//!
//! // Index a document
//! let article = Article {
//!     id: "1".to_string(),
//!     title: "Rust Web Framework".to_string(),
//!     content: "Building web apps with Rust".to_string(),
//! };
//! driver.index(&article).await?;
//!
//! // Search
//! let results = driver.search::<Article>("rust", None).await?;
//! assert_eq!(results.hits[0].document.id, "1");
//! # Ok(())
//! # }
//! ```
//!
//! ## Using PostgreSQL Full-Text Search
//!
//! Enable the `postgres` feature. PostgreSQL indexes the table directly.
//! The result model should accept `id` and the searchable, sortable and filterable columns.
//! Updates and deletes belong in the ORM. Calling `drop_fts_index` removes only the GIN index.
//!
//! ```no_run
//! # #[cfg(feature = "postgres")]
//! # async fn example<Article: rf_search::Searchable>() -> Result<(), Box<dyn std::error::Error>> {
//! use rf_search::{drivers::PostgresSearchDriver, SearchDriver};
//! use sqlx::PgPool;
//! let pool = PgPool::connect("postgresql://localhost/mydb").await?;
//! let driver = PostgresSearchDriver::new(pool);
//!
//! // Create FTS index
//! driver.create_fts_index("articles", vec!["title", "content"]).await?;
//!
//! // Search (indexing happens automatically on INSERT/UPDATE)
//! let results = driver.search::<Article>("rust framework", None).await?;
//! # Ok(())
//! # }
//! ```

// Re-export the original in-memory search engine
pub use in_memory::*;

// Export new driver-based search
pub mod driver;
pub mod drivers;
pub mod orm_integration;
pub mod scout;
#[cfg(feature = "scout-orm")]
pub mod scout_observer;
#[cfg(feature = "scout-orm")]
pub mod scout_outbox;
pub mod searchable;

#[cfg(feature = "postgres")]
mod postgres_identifier;

#[cfg(feature = "semantic")]
pub mod semantic;

#[cfg(feature = "metrics")]
pub mod metrics;

pub use driver::{ConfigurableDriver, Result, SearchDriver, SearchError};
pub use scout::Scout;
pub use searchable::{MembershipFilter, SearchHit, SearchOptions, SearchResult, Searchable};

#[cfg(feature = "metrics")]
pub use metrics::MetricsWrapper;

// In-memory search engine (original implementation)
mod in_memory {
    use async_trait::async_trait;
    use rust_stemmers::{Algorithm, Stemmer};
    use serde::{Deserialize, Serialize};
    use std::collections::{HashMap, HashSet};
    use thiserror::Error;
    use unicode_segmentation::UnicodeSegmentation;

    /// Search errors
    #[derive(Debug, Error)]
    pub enum SearchError {
        #[error("Document not found: {0}")]
        DocumentNotFound(String),

        #[error("Index error: {0}")]
        IndexError(String),

        #[error("Query error: {0}")]
        QueryError(String),
    }

    pub type SearchResult<T> = Result<T, SearchError>;

    /// Searchable document (legacy interface)
    pub trait SearchableDoc {
        /// Get document ID
        fn id(&self) -> &str;

        /// Get searchable fields
        fn searchable_fields(&self) -> Vec<String>;
    }

    /// Document to be indexed
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct Document {
        pub id: String,
        pub fields: HashMap<String, String>,
        pub metadata: HashMap<String, serde_json::Value>,
    }

    impl Document {
        /// Create a new document
        pub fn new(id: impl Into<String>) -> Self {
            Self {
                id: id.into(),
                fields: HashMap::new(),
                metadata: HashMap::new(),
            }
        }

        /// Add a field
        pub fn field(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
            self.fields.insert(name.into(), value.into());
            self
        }

        /// Add metadata
        pub fn meta<T: Serialize>(
            mut self,
            key: impl Into<String>,
            value: T,
        ) -> Result<Self, serde_json::Error> {
            self.metadata
                .insert(key.into(), serde_json::to_value(value)?);
            Ok(self)
        }
    }

    /// Search result
    #[derive(Debug, Clone)]
    pub struct SearchHit {
        pub id: String,
        pub score: f32,
        pub fields: HashMap<String, String>,
        pub metadata: HashMap<String, serde_json::Value>,
    }

    /// Search query
    pub struct Query {
        text: String,
        fuzzy: Option<f32>,
        limit: usize,
        offset: usize,
    }

    impl Query {
        /// Create a new query
        pub fn new(text: impl Into<String>) -> Self {
            Self {
                text: text.into(),
                fuzzy: None,
                limit: 10,
                offset: 0,
            }
        }

        /// Enable fuzzy matching
        pub fn fuzzy(mut self, threshold: f32) -> Self {
            self.fuzzy = Some(threshold);
            self
        }

        /// Set result limit
        pub fn limit(mut self, limit: usize) -> Self {
            self.limit = limit;
            self
        }

        /// Set result offset
        pub fn offset(mut self, offset: usize) -> Self {
            self.offset = offset;
            self
        }
    }

    /// Levenshtein edit distance between two strings.
    fn levenshtein(a: &str, b: &str) -> usize {
        let a: Vec<char> = a.chars().collect();
        let b: Vec<char> = b.chars().collect();
        if a.is_empty() {
            return b.len();
        }
        if b.is_empty() {
            return a.len();
        }

        // Single-row dynamic programming table.
        let mut prev: Vec<usize> = (0..=b.len()).collect();
        let mut curr: Vec<usize> = vec![0; b.len() + 1];

        for (i, ca) in a.iter().enumerate() {
            curr[0] = i + 1;
            for (j, cb) in b.iter().enumerate() {
                let cost = if ca == cb { 0 } else { 1 };
                curr[j + 1] = (prev[j + 1] + 1) // deletion
                    .min(curr[j] + 1) // insertion
                    .min(prev[j] + cost); // substitution
            }
            std::mem::swap(&mut prev, &mut curr);
        }

        prev[b.len()]
    }

    /// Normalized similarity in `[0.0, 1.0]` derived from edit distance.
    ///
    /// `1.0` means identical; `0.0` means completely dissimilar.
    fn similarity(a: &str, b: &str) -> f32 {
        let max_len = a.chars().count().max(b.chars().count());
        if max_len == 0 {
            return 1.0;
        }
        1.0 - (levenshtein(a, b) as f32 / max_len as f32)
    }

    /// Tokenizer for splitting text into terms
    struct Tokenizer {
        stemmer: Stemmer,
    }

    impl Tokenizer {
        fn new() -> Self {
            Self {
                stemmer: Stemmer::create(Algorithm::English),
            }
        }

        fn tokenize(&self, text: &str) -> Vec<String> {
            text.unicode_words()
                .map(|word| word.to_lowercase())
                .map(|word| self.stemmer.stem(&word).to_string())
                .collect()
        }
    }

    /// Inverted index for fast searching
    #[derive(Default)]
    struct InvertedIndex {
        index: HashMap<String, HashSet<String>>,
    }

    impl InvertedIndex {
        fn new() -> Self {
            Self {
                index: HashMap::new(),
            }
        }

        fn add_term(&mut self, term: &str, doc_id: &str) {
            self.index
                .entry(term.to_string())
                .or_default()
                .insert(doc_id.to_string());
        }

        fn get_documents(&self, term: &str) -> Option<&HashSet<String>> {
            self.index.get(term)
        }

        /// Iterate over all (term, documents) pairs (used for fuzzy matching).
        fn iter(&self) -> impl Iterator<Item = (&String, &HashSet<String>)> {
            self.index.iter()
        }

        fn remove_document(&mut self, doc_id: &str) {
            self.index.retain(|_, docs| {
                docs.remove(doc_id);
                !docs.is_empty()
            });
        }
    }

    /// In-memory search engine
    pub struct SearchEngine {
        documents: HashMap<String, Document>,
        index: InvertedIndex,
        tokenizer: Tokenizer,
    }

    impl SearchEngine {
        /// Create a new search engine
        pub fn new() -> Self {
            Self {
                documents: HashMap::new(),
                index: InvertedIndex::new(),
                tokenizer: Tokenizer::new(),
            }
        }

        /// Index a document
        pub fn index(&mut self, document: Document) -> SearchResult<()> {
            let doc_id = document.id.clone();
            if self.documents.contains_key(&doc_id) {
                self.index.remove_document(&doc_id);
            }

            // Tokenize and index all fields
            for field_value in document.fields.values() {
                let tokens = self.tokenizer.tokenize(field_value);
                for token in tokens {
                    self.index.add_term(&token, &doc_id);
                }
            }

            self.documents.insert(doc_id, document);
            Ok(())
        }

        /// Remove a document from index
        pub fn remove(&mut self, doc_id: &str) -> SearchResult<()> {
            self.index.remove_document(doc_id);
            self.documents
                .remove(doc_id)
                .ok_or_else(|| SearchError::DocumentNotFound(doc_id.to_string()))?;
            Ok(())
        }

        /// Search for documents
        pub fn search(&self, query: &Query) -> SearchResult<Vec<SearchHit>> {
            let tokens = self.tokenizer.tokenize(&query.text);

            // Find matching documents
            let mut doc_scores: HashMap<String, f32> = HashMap::new();

            for token in &tokens {
                match query.fuzzy {
                    // Fuzzy matching enabled: score every indexed term whose
                    // similarity to the query token meets the threshold. Exact
                    // matches naturally score 1.0; close typos score by similarity.
                    Some(threshold) => {
                        for (term, docs) in self.index.iter() {
                            let sim = similarity(token, term);
                            if sim >= threshold {
                                for doc_id in docs {
                                    *doc_scores.entry(doc_id.clone()).or_insert(0.0) += sim;
                                }
                            }
                        }
                    }
                    // Exact matching (default).
                    None => {
                        if let Some(docs) = self.index.get_documents(token) {
                            for doc_id in docs {
                                *doc_scores.entry(doc_id.clone()).or_insert(0.0) += 1.0;
                            }
                        }
                    }
                }
            }

            // Convert to search hits
            let mut hits: Vec<SearchHit> = doc_scores
                .into_iter()
                .filter_map(|(id, score)| {
                    self.documents.get(&id).map(|doc| SearchHit {
                        id: id.clone(),
                        score,
                        fields: doc.fields.clone(),
                        metadata: doc.metadata.clone(),
                    })
                })
                .collect();

            // Sort by score descending; treat NaN as equal to avoid panic
            hits.sort_by(|a, b| {
                b.score
                    .partial_cmp(&a.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.id.cmp(&b.id))
            });

            // Apply pagination
            let start = query.offset.min(hits.len());
            let end = start.saturating_add(query.limit).min(hits.len());
            Ok(hits[start..end].to_vec())
        }

        /// Get document count
        pub fn count(&self) -> usize {
            self.documents.len()
        }

        /// Get term count in index
        pub fn term_count(&self) -> usize {
            self.index.index.len()
        }
    }

    impl Default for SearchEngine {
        fn default() -> Self {
            Self::new()
        }
    }

    /// Async search engine (for future database integration)
    #[async_trait]
    pub trait AsyncSearchEngine: Send + Sync {
        async fn index(&self, document: Document) -> SearchResult<()>;
        async fn search(&self, query: &Query) -> SearchResult<Vec<SearchHit>>;
        async fn remove(&self, doc_id: &str) -> SearchResult<()>;
        async fn count(&self) -> SearchResult<usize>;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_in_memory_search_engine() {
        let mut engine = SearchEngine::new();
        let doc = Document::new("1").field("title", "Rust Programming");

        engine.index(doc).unwrap();
        assert_eq!(engine.count(), 1);
    }

    #[test]
    fn test_search_with_query() {
        let mut engine = SearchEngine::new();

        engine
            .index(Document::new("1").field("title", "Rust Programming"))
            .unwrap();
        engine
            .index(Document::new("2").field("title", "Python Programming"))
            .unwrap();

        let query = Query::new("Rust");
        let results = engine.search(&query).unwrap();

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, "1");
    }

    #[test]
    fn test_fuzzy_matches_typo() {
        let mut engine = SearchEngine::new();
        engine
            .index(Document::new("1").field("title", "Rust Programming"))
            .unwrap();

        // Exact search for a typo misses.
        let exact = engine.search(&Query::new("programmng")).unwrap();
        assert!(exact.is_empty(), "exact search for a typo should miss");

        // Fuzzy search recovers the typo'd term.
        let fuzzy = engine
            .search(&Query::new("programmng").fuzzy(0.7).limit(10))
            .unwrap();
        assert_eq!(fuzzy.len(), 1, "fuzzy search should match the typo'd term");
        assert_eq!(fuzzy[0].id, "1");
    }
}
