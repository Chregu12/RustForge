//! Process-local search backed by the same inverted index as `SearchEngine`.
use crate::{
    Document, Query, Result, SearchDriver, SearchEngine, SearchError, SearchHit, SearchOptions,
    SearchResult, Searchable,
};
use async_trait::async_trait;
use serde_json::Value;
use std::{collections::HashMap, sync::RwLock, time::Instant};

/// In-memory indexes are isolated by `Searchable::index_name`. They are lost on restart.
#[derive(Default)]
pub struct InMemoryDriver {
    indexes: RwLock<HashMap<&'static str, SearchEngine>>,
}

fn lock_error<T>(_: std::sync::PoisonError<T>) -> SearchError {
    SearchError::IndexError("in-memory search lock poisoned".into())
}

fn searchable_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        _ => value.to_string(),
    }
}

impl InMemoryDriver {
    pub fn new() -> Self {
        Self::default()
    }

    fn document<T: Searchable>(item: &T) -> Result<Document> {
        let model = serde_json::to_value(item.to_searchable())
            .map_err(|e| SearchError::SerializationError(e.to_string()))?;
        if !model.is_object() {
            return Err(SearchError::SerializationError("expected an object".into()));
        }
        let mut doc = Document::new(item.search_id());
        for name in T::searchable_fields() {
            if let Some(value) = model.get(name) {
                doc = doc.field(name, searchable_text(value));
            }
        }
        doc.metadata.insert("model".into(), model);
        Ok(doc)
    }
}

#[async_trait]
impl SearchDriver for InMemoryDriver {
    async fn index<T: Searchable>(&self, document: &T) -> Result<()> {
        self.index_many(vec![document]).await
    }

    async fn index_many<T: Searchable>(&self, documents: Vec<&T>) -> Result<()> {
        let docs = documents
            .into_iter()
            .map(Self::document)
            .collect::<Result<Vec<_>>>()?;
        let mut indexes = self.indexes.write().map_err(lock_error)?;
        let index = indexes.entry(T::index_name()).or_default();
        for doc in docs {
            index
                .index(doc)
                .map_err(|e| SearchError::IndexError(e.to_string()))?;
        }
        Ok(())
    }

    async fn update<T: Searchable>(&self, document: &T) -> Result<()> {
        self.index(document).await
    }

    async fn search<T: Searchable>(
        &self,
        query: &str,
        options: Option<SearchOptions>,
    ) -> Result<SearchResult<T::Model>> {
        let started = Instant::now();
        let options = options.unwrap_or_default();
        options.validate_fields::<T>()?;
        if options.matches_no_documents() {
            return Ok(SearchResult::new(query.into()));
        }
        let mut matches = {
            let indexes = self.indexes.read().map_err(lock_error)?;
            match indexes.get(T::index_name()) {
                Some(index) => index
                    .search(&Query::new(query).limit(index.count()))
                    .map_err(|e| SearchError::SearchError(e.to_string()))?,
                None => Vec::new(),
            }
        };
        matches.retain(|hit| {
            options.filters.iter().all(|(name, expected)| {
                hit.metadata["model"]
                    .get(name)
                    .is_some_and(|v| !v.is_null() && searchable_text(v) == *expected)
            }) && options.membership_filters.iter().all(|filter| {
                if filter.values.is_empty() {
                    return true;
                }
                hit.metadata["model"]
                    .get(&filter.field)
                    .filter(|value| !value.is_null())
                    .is_some_and(|value| {
                        filter.values.contains(&searchable_text(value)) != filter.negated
                    })
            })
        });
        if let Some((name, asc)) = &options.sort {
            matches.sort_by(|a, b| {
                let a = &a.metadata["model"][name];
                let b = &b.metadata["model"][name];
                let order = match (a.as_i64(), b.as_i64(), a.as_f64(), b.as_f64()) {
                    (Some(a), Some(b), _, _) => a.cmp(&b),
                    (_, _, Some(a), Some(b)) => a.total_cmp(&b),
                    _ => searchable_text(a).cmp(&searchable_text(b)),
                };
                if *asc {
                    order
                } else {
                    order.reverse()
                }
            });
        }
        let total = matches.len();
        let hits = matches
            .into_iter()
            .skip(options.offset)
            .take(options.limit)
            .map(|mut hit| {
                let model = hit
                    .metadata
                    .remove("model")
                    .ok_or_else(|| SearchError::SerializationError("missing document".into()))?;
                serde_json::from_value(model)
                    .map(|doc| SearchHit::new(doc, f64::from(hit.score)))
                    .map_err(|e| SearchError::SerializationError(e.to_string()))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(SearchResult {
            hits,
            total,
            query: query.into(),
            processing_time_ms: started.elapsed().as_millis() as u64,
            page: None,
            per_page: None,
        })
    }

    async fn delete<T: Searchable>(&self, id: &str) -> Result<()> {
        if let Some(index) = self
            .indexes
            .write()
            .map_err(lock_error)?
            .get_mut(T::index_name())
        {
            // Deletion events can be delivered more than once.
            match index.remove(id) {
                Ok(()) | Err(crate::in_memory::SearchError::DocumentNotFound(_)) => (),
                Err(error) => return Err(SearchError::IndexError(error.to_string())),
            }
        }
        Ok(())
    }

    async fn clear_index<T: Searchable>(&self) -> Result<()> {
        self.indexes
            .write()
            .map_err(lock_error)?
            .remove(T::index_name());
        Ok(())
    }

    async fn count<T: Searchable>(&self) -> Result<usize> {
        Ok(self
            .indexes
            .read()
            .map_err(lock_error)?
            .get(T::index_name())
            .map_or(0, SearchEngine::count))
    }

    async fn health_check(&self) -> Result<()> {
        drop(self.indexes.read().map_err(lock_error)?);
        Ok(())
    }
}
