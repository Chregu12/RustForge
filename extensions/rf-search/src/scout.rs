//! Search index lifecycle for models whose source of truth is the application.

use std::num::NonZeroUsize;

use futures::{Stream, StreamExt};

use crate::{
    ConfigurableDriver, Result, SearchDriver, SearchError, SearchOptions, SearchResult, Searchable,
};

/// Apply model changes after the source transaction commits. When used in a
/// queue, load the current model in the worker to avoid indexing stale fields.
pub struct Scout<'a, D> {
    driver: &'a D,
    sync_enabled: bool,
}

impl<'a, D: SearchDriver> Scout<'a, D> {
    pub fn new(driver: &'a D) -> Self {
        Self {
            driver,
            sync_enabled: true,
        }
    }

    /// Return a handle that suppresses incremental model changes. Use it
    /// only within the batch that should skip synchronization. Explicit
    /// imports, flushes and settings changes remain available.
    pub fn without_syncing(&self) -> Self {
        Self {
            driver: self.driver,
            sync_enabled: false,
        }
    }

    /// Synchronize one saved record. If the model becomes ineligible, remove
    /// the existing index record. Index IDs must be stable.
    pub async fn sync<T: Searchable>(&self, model: &T) -> Result<()> {
        if !self.sync_enabled {
            return Ok(());
        }
        if model.should_be_searchable() {
            self.driver.index(model).await
        } else {
            self.driver.delete::<T>(&model.search_id()).await
        }
    }

    /// Remove a deleted model by its former index key.
    pub async fn remove<T: Searchable>(&self, id: &str) -> Result<()> {
        if !self.sync_enabled {
            return Ok(());
        }
        self.driver.delete::<T>(id).await
    }

    /// Import eligible models from a paginated source stream. Each completed
    /// batch is independent. Replaying source rows after a worker restart
    /// upserts the same IDs. Errors stop import at the failed batch.
    pub async fn import<T, S>(&self, source: S, batch_size: NonZeroUsize) -> Result<usize>
    where
        T: Searchable,
        S: Stream<Item = Result<T>>,
    {
        let mut source = std::pin::pin!(source);
        let mut batch = Vec::new();
        let mut count = 0usize;
        while let Some(model) = source.next().await {
            let model = model?;
            if model.should_be_searchable() {
                batch.push(model);
            }
            if batch.len() == batch_size.get() {
                self.driver.index_many(batch.iter().collect()).await?;
                count += batch.len();
                batch.clear();
            }
        }
        if !batch.is_empty() {
            self.driver.index_many(batch.iter().collect()).await?;
            count += batch.len();
        }
        Ok(count)
    }

    /// Read a one-based Scout page and expose consistent pagination metadata
    /// across drivers. Options supply filtering, ranking and highlighting.
    pub async fn paginate<T: Searchable>(
        &self,
        query: &str,
        page: NonZeroUsize,
        per_page: NonZeroUsize,
        options: SearchOptions,
    ) -> Result<SearchResult<T::Model>> {
        let offset = (page.get() - 1)
            .checked_mul(per_page.get())
            .ok_or_else(|| SearchError::InvalidQuery("page offset is too large".into()))?;
        let result = self
            .driver
            .search::<T>(query, Some(options.offset(offset).limit(per_page.get())))
            .await?;
        Ok(result.with_pagination(page.get(), per_page.get()))
    }

    /// Remove all searchable documents from a detached search index.
    /// For live PostgreSQL text search use `PostgresSearchDriver::drop_fts_index`
    /// when removing only the optimization index is intended.
    pub async fn flush<T: Searchable>(&self) -> Result<()> {
        self.driver.clear_index::<T>().await
    }
}

impl<D: ConfigurableDriver> Scout<'_, D> {
    /// Apply the search engine settings from the model.
    pub async fn sync_settings<T: Searchable>(&self) -> Result<()> {
        self.driver.configure_index::<T>().await
    }
}
