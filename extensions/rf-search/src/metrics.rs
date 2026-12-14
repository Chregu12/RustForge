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
            measure_search(self.inner.search::<T>(query, options)).await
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

#[cfg(feature = "metrics")]
async fn measure_search<T>(search: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    rf_metrics::SEARCH_QUERIES.inc();
    let _timer = rf_metrics::SEARCH_DURATION.start_timer();
    let result = search.await;
    if result.is_err() {
        rf_metrics::SEARCH_ERRORS.inc();
    }
    result
}

#[cfg(all(test, feature = "metrics"))]
mod tests {
    use super::*;
    use crate::driver::SearchError;

    #[tokio::test]
    async fn metrics_record_duration_on_success_and_error() {
        let queries = rf_metrics::SEARCH_QUERIES.get();
        let errors = rf_metrics::SEARCH_ERRORS.get();
        let samples = rf_metrics::SEARCH_DURATION.get_sample_count();

        let result = measure_search(async { Ok(42) }).await.unwrap();
        assert_eq!(result, 42);
        let failure = measure_search::<()>(async {
            Err(SearchError::SearchError("backend unavailable".into()))
        }).await;
        assert!(matches!(failure, Err(SearchError::SearchError(_))));
        assert_eq!(rf_metrics::SEARCH_QUERIES.get(), queries + 2.0);
        assert_eq!(rf_metrics::SEARCH_ERRORS.get(), errors + 1.0);
        assert_eq!(rf_metrics::SEARCH_DURATION.get_sample_count(), samples + 2);
    }
}
