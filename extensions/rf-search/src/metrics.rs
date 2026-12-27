//! Metrics wrapper for search operations
//!
//! Provides automatic metrics collection for search driver operations.

use crate::driver::{Result, SearchDriver};
use crate::searchable::{SearchOptions, SearchResult, Searchable};
use async_trait::async_trait;
use std::sync::Arc;

/// Wrapper that adds metrics to any SearchDriver
pub struct MetricsWrapper<D: SearchDriver> {
    inner: Arc<D>,
}

impl<D: SearchDriver> MetricsWrapper<D> {
    /// Create a new metrics wrapper
    pub fn new(driver: D) -> Self {
        Self {
            inner: Arc::new(driver),
        }
    }

    /// Get a reference to the inner driver
    pub fn inner(&self) -> &D {
        &self.inner
    }
}

#[async_trait]
impl<D: SearchDriver + 'static> SearchDriver for MetricsWrapper<D> {
    async fn index<T: Searchable>(&self, document: &T) -> Result<()> {
        self.inner.index(document).await
    }

    async fn index_many<T: Searchable>(&self, documents: Vec<&T>) -> Result<()> {
        self.inner.index_many(documents).await
    }

    async fn search<T: Searchable>(
        &self,
        query: &str,
        options: Option<SearchOptions>,
    ) -> Result<SearchResult<T::Model>> {
        #[cfg(feature = "metrics")]
        {
            rf_metrics::SEARCH_QUERIES.inc();
            let timer = rf_metrics::SEARCH_DURATION.start_timer();

            let result = self.inner.search::<T>(query, options).await;

            match &result {
                Ok(_) => {
                    // Success - timer will automatically record duration on drop
                }
                Err(_) => {
                    rf_metrics::SEARCH_ERRORS.inc();
                }
            }

            drop(timer);
            result
        }

        #[cfg(not(feature = "metrics"))]
        {
            self.inner.search::<T>(query, options).await
        }
    }

    async fn delete<T: Searchable>(&self, id: &str) -> Result<()> {
        self.inner.delete::<T>(id).await
    }

    async fn update<T: Searchable>(&self, document: &T) -> Result<()> {
        self.inner.update(document).await
    }

    async fn clear_index<T: Searchable>(&self) -> Result<()> {
        self.inner.clear_index::<T>().await
    }

    async fn count<T: Searchable>(&self) -> Result<usize> {
        self.inner.count::<T>().await
    }

    async fn health_check(&self) -> Result<()> {
        self.inner.health_check().await
    }
}

#[cfg(test)]
#[cfg(feature = "metrics")]
mod tests {
    use super::*;
    use crate::drivers::InMemoryDriver;
    use crate::searchable::Searchable;
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Clone, Serialize, Deserialize)]
    struct TestDoc {
        id: String,
        title: String,
    }

    impl Searchable for TestDoc {
        type Model = Self;

        fn search_id(&self) -> String {
            self.id.clone()
        }

        fn searchable_fields() -> Vec<&'static str> {
            vec!["title"]
        }
        fn to_searchable(&self) -> Self {
            self.clone()
        }
        fn index_name() -> &'static str {
            "docs"
        }
        fn filterable_fields() -> Vec<&'static str> {
            vec!["id"]
        }
        fn sortable_fields() -> Vec<&'static str> {
            vec!["title"]
        }
    }

    #[tokio::test]
    async fn test_metrics_wrapper() {
        let wrapped = MetricsWrapper::new(InMemoryDriver::new());
        let doc = TestDoc {
            id: "1".into(),
            title: "Test Document".into(),
        };
        let next = TestDoc {
            id: "2".into(),
            title: "Test Answer".into(),
        };
        wrapped.index_many(vec![&doc, &next]).await.unwrap();
        let initial_queries = rf_metrics::SEARCH_QUERIES.get();
        let initial_errors = rf_metrics::SEARCH_ERRORS.get();
        let initial_durations = rf_metrics::SEARCH_DURATION.get_sample_count();
        let result = wrapped
            .search::<TestDoc>(
                "Test",
                Some(SearchOptions::new().sort_by("title", true).limit(1)),
            )
            .await
            .unwrap();
        assert_eq!(result.total, 2);
        assert_eq!(result.hits.len(), 1);
        assert_eq!(result.hits[0].document.id, "2");
        assert!(wrapped
            .search::<TestDoc>("Test", Some(SearchOptions::new().filter("private", "x")))
            .await
            .is_err());
        assert_eq!(rf_metrics::SEARCH_QUERIES.get(), initial_queries + 2.0);
        assert_eq!(rf_metrics::SEARCH_ERRORS.get(), initial_errors + 1.0);
        assert_eq!(
            rf_metrics::SEARCH_DURATION.get_sample_count(),
            initial_durations + 2
        );

        wrapped
            .update(&TestDoc {
                id: "1".into(),
                title: "Changed".into(),
            })
            .await
            .unwrap();
        let filtered = wrapped
            .search::<TestDoc>("Test", Some(SearchOptions::new().filter("id", "1")))
            .await
            .unwrap();
        assert_eq!(filtered.total, 0);
        assert_eq!(
            wrapped
                .search::<TestDoc>("Changed", None)
                .await
                .unwrap()
                .hits
                .len(),
            1
        );
        assert_eq!(wrapped.count::<TestDoc>().await.unwrap(), 2);
        wrapped.delete::<TestDoc>("2").await.unwrap();
        assert_eq!(wrapped.count::<TestDoc>().await.unwrap(), 1);
        wrapped.clear_index::<TestDoc>().await.unwrap();
        assert_eq!(wrapped.count::<TestDoc>().await.unwrap(), 0);
    }
}
