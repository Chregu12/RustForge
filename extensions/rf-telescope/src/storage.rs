//! Storage for Telescope entries

use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};
use tokio::sync::RwLock;
use uuid::Uuid;

mod sqlite;

/// Type of telescope entry
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum EntryType {
    Request,
    Query,
    Exception,
    Cache,
    Job,
    Mail,
    #[serde(rename = "http_client")]
    HttpClient,
    Gate,
    Command,
    Schedule,
    Redis,
    Batch,
    Dump,
    Event,
    Log,
    Model,
    Notification,
    View,
}

impl EntryType {
    pub(crate) fn all_types() -> [Self; 18] {
        [
            Self::Request,
            Self::Query,
            Self::Exception,
            Self::Cache,
            Self::Job,
            Self::Mail,
            Self::HttpClient,
            Self::Gate,
            Self::Command,
            Self::Schedule,
            Self::Redis,
            Self::Batch,
            Self::Dump,
            Self::Event,
            Self::Log,
            Self::Model,
            Self::Notification,
            Self::View,
        ]
    }

    pub(crate) fn section(&self) -> &'static str {
        match self {
            Self::Request => "requests",
            Self::Query => "queries",
            Self::Exception => "exceptions",
            Self::Cache => "cache",
            Self::Job => "jobs",
            Self::Mail => "mail",
            Self::HttpClient => "http-client",
            Self::Gate => "gates",
            Self::Command => "commands",
            Self::Schedule => "schedules",
            Self::Redis => "redis",
            Self::Batch => "batches",
            Self::Dump => "dumps",
            Self::Event => "events",
            Self::Log => "logs",
            Self::Model => "models",
            Self::Notification => "notifications",
            Self::View => "views",
        }
    }
}

/// Base telescope entry
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub id: String,
    pub entry_type: EntryType,
    pub content: serde_json::Value,
    pub created_at: Timestamp,
    pub tags: Vec<String>,
}

impl Entry {
    /// Create a new entry
    pub fn new(entry_type: EntryType, content: serde_json::Value) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            entry_type,
            content,
            created_at: Timestamp::now(),
            tags: Vec::new(),
        }
    }

    /// Add a tag to the entry
    pub fn with_tag(mut self, tag: impl Into<String>) -> Self {
        self.tags.push(tag.into());
        self
    }

    /// Add multiple tags
    pub fn with_tags(mut self, tags: Vec<String>) -> Self {
        self.tags.extend(tags);
        self
    }
}

#[derive(Default, Serialize)]
pub(crate) struct Stats {
    write_failures: u64,
    total_entries: usize,
    requests: usize,
    queries: usize,
    exceptions: usize,
    cache: usize,
    jobs: usize,
    mail: usize,
    by_type: BTreeMap<String, usize>,
}

/// Storage for telescope entries
#[derive(Default)]
struct History {
    by_time: BTreeMap<(Timestamp, String), Entry>,
    timestamps: HashMap<String, Timestamp>,
}

impl History {
    fn discard_before(&mut self, cutoff: Timestamp, capacity: usize) {
        while self
            .by_time
            .first_key_value()
            .is_some_and(|((when, _), _)| *when < cutoff || self.by_time.len() > capacity)
        {
            if let Some(((_, id), _)) = self.by_time.pop_first() {
                self.timestamps.remove(&id);
            }
        }
    }
}

fn cutoff(hours: i64) -> Timestamp {
    hours
        .max(0)
        .checked_mul(3600)
        .map(SignedDuration::from_secs)
        .and_then(|period| Timestamp::now().checked_sub(period).ok())
        .unwrap_or(Timestamp::MIN)
}

/// Clones share a single bounded history. The time and ID indexes are
/// updated together, including when an entry ID is reused.
#[derive(Clone)]
pub struct Storage {
    history: Arc<RwLock<History>>,
    capacity: usize,
    retention_hours: Option<u32>,
    database: Option<sqlite::Database>,
    write_failures: Arc<AtomicU64>,
    #[cfg(feature = "distributed-pulse")]
    pulse: Option<crate::pulse::Pulse>,
}

impl Storage {
    pub fn new() -> Self {
        Self::with_capacity(10_000)
    }

    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            history: Arc::default(),
            capacity,
            retention_hours: None,
            database: None,
            write_failures: Arc::default(),
            #[cfg(feature = "distributed-pulse")]
            pulse: None,
        }
    }

    /// Open bounded, durable telemetry storage in an application-owned directory.
    pub async fn sqlite(
        path: impl AsRef<std::path::Path>,
        retention_hours: u32,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(retention_hours > 0, "Telescope retention must be positive");
        let database = sqlite::Database::open(path.as_ref()).await?;
        database.prune(i64::from(retention_hours)).await?;
        Ok(Self {
            database: Some(database),
            retention_hours: Some(retention_hours),
            ..Self::new()
        })
    }

    #[cfg(feature = "distributed-pulse")]
    pub(crate) fn set_pulse(&mut self, pulse: Option<crate::pulse::Pulse>) {
        self.pulse = pulse;
    }

    pub(crate) fn set_retention(&mut self, hours: u32) {
        self.retention_hours = Some(hours);
    }

    fn visible_since(&self) -> Timestamp {
        self.retention_hours
            .map_or(Timestamp::MIN, |hours| cutoff(i64::from(hours)))
    }

    pub async fn store(&self, entry: Entry) {
        if self.try_store(entry).await.is_err() {
            self.write_failures.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub async fn try_store(&self, mut entry: Entry) -> anyhow::Result<()> {
        redact(&mut entry.content);
        #[cfg(feature = "distributed-pulse")]
        if let Some(pulse) = &self.pulse {
            pulse.watcher_entry(&entry).await;
        }
        if let Some(database) = &self.database {
            return database.store(self, &entry).await;
        }
        let mut history = self.history.write().await;
        if let Some(previous) = history
            .timestamps
            .insert(entry.id.clone(), entry.created_at)
        {
            history.by_time.remove(&(previous, entry.id.clone()));
        }
        history
            .by_time
            .insert((entry.created_at, entry.id.clone()), entry);
        history.discard_before(self.visible_since(), self.capacity);
        Ok(())
    }

    pub async fn get(&self, id: &str) -> Option<Entry> {
        self.try_get(id).await.unwrap_or_default()
    }

    pub async fn try_get(&self, id: &str) -> anyhow::Result<Option<Entry>> {
        if let Some(database) = &self.database {
            return database.get(self, id).await;
        }
        let history = self.history.read().await;
        Ok(history.timestamps.get(id).and_then(|when| {
            (*when >= self.visible_since())
                .then(|| history.by_time.get(&(*when, id.to_owned())).cloned())
                .flatten()
        }))
    }

    pub(crate) async fn stats(&self, allowed: Option<&[EntryType]>) -> anyhow::Result<Stats> {
        let entries = self
            .try_paginate_visible(None, allowed, None, 0, self.capacity)
            .await?
            .0;
        let mut stats = Stats {
            write_failures: if allowed.is_none() {
                self.write_failures.load(Ordering::Relaxed)
            } else {
                0
            },
            ..Stats::default()
        };
        for entry in entries {
            stats.total_entries += 1;
            if let serde_json::Value::String(kind) = serde_json::to_value(&entry.entry_type)? {
                *stats.by_type.entry(kind).or_default() += 1;
            }
            match entry.entry_type {
                EntryType::Request => stats.requests += 1,
                EntryType::Query => stats.queries += 1,
                EntryType::Exception => stats.exceptions += 1,
                EntryType::Cache => stats.cache += 1,
                EntryType::Job => stats.jobs += 1,
                EntryType::Mail => stats.mail += 1,
                _ => {}
            }
        }
        Ok(stats)
    }

    pub async fn all(&self) -> Vec<Entry> {
        self.paginate(None, 0, self.capacity).await.0
    }

    pub async fn by_type(&self, entry_type: EntryType) -> Vec<Entry> {
        self.paginate(Some(entry_type), 0, self.capacity).await.0
    }

    /// Return a zero-based page in reverse chronological order. Only entries
    /// on the requested page are cloned.
    pub async fn paginate(
        &self,
        entry_type: Option<EntryType>,
        page: usize,
        per_page: usize,
    ) -> (Vec<Entry>, usize) {
        self.try_paginate(entry_type, None, page, per_page)
            .await
            .unwrap_or_default()
    }

    pub async fn try_paginate(
        &self,
        entry_type: Option<EntryType>,
        tag: Option<&str>,
        page: usize,
        per_page: usize,
    ) -> anyhow::Result<(Vec<Entry>, usize)> {
        self.try_paginate_visible(entry_type, None, tag, page, per_page)
            .await
    }

    pub(crate) async fn try_paginate_visible(
        &self,
        entry_type: Option<EntryType>,
        allowed: Option<&[EntryType]>,
        tag: Option<&str>,
        page: usize,
        per_page: usize,
    ) -> anyhow::Result<(Vec<Entry>, usize)> {
        let start = page.saturating_mul(per_page);
        let matches = |entry: &Entry| {
            entry_type
                .as_ref()
                .is_none_or(|kind| kind == &entry.entry_type)
                && allowed.is_none_or(|kinds| kinds.contains(&entry.entry_type))
                && tag.is_none_or(|tag| entry.tags.iter().any(|value| value == tag))
        };
        fn page_of<'a>(
            entries: impl Iterator<Item = &'a Entry>,
            start: usize,
            limit: usize,
        ) -> (Vec<Entry>, usize) {
            let mut page = Vec::new();
            let mut total = 0;
            for entry in entries {
                if total >= start && page.len() < limit {
                    page.push(entry.clone());
                }
                total += 1;
            }
            (page, total)
        }
        if let Some(database) = &self.database {
            return database
                .page(self, entry_type, allowed, tag, start, per_page)
                .await;
        }
        let history = self.history.read().await;
        let cutoff = self.visible_since();
        let entries = history
            .by_time
            .values()
            .rev()
            .take_while(|entry| entry.created_at >= cutoff)
            .filter(|entry| matches(entry));
        Ok(page_of(entries, start, per_page))
    }

    pub async fn prune(&self, older_than_hours: i64) {
        let _ = self.try_prune(older_than_hours).await;
    }

    pub async fn try_prune(&self, older_than_hours: i64) -> anyhow::Result<()> {
        if let Some(database) = &self.database {
            return database.prune(older_than_hours).await;
        }
        self.history
            .write()
            .await
            .discard_before(cutoff(older_than_hours), self.capacity);
        Ok(())
    }

    pub async fn clear(&self) {
        if let Some(database) = &self.database {
            let _ = database.clear().await;
        } else {
            *self.history.write().await = History::default();
        }
    }

    pub async fn count(&self, entry_type: Option<EntryType>) -> usize {
        self.paginate(entry_type, 0, 0).await.1
    }
}

fn redact(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(fields) => {
            for (key, field) in fields {
                let normalized = key.to_ascii_lowercase().replace('-', "_");
                if normalized == "bindings" {
                    if let Some(items) = field.as_array_mut() {
                        for item in items {
                            *item = serde_json::Value::String("[redacted]".to_owned());
                        }
                    } else {
                        *field = serde_json::Value::Null;
                    }
                    continue;
                }
                if [
                    "password",
                    "secret",
                    "token",
                    "authorization",
                    "cookie",
                    "api_key",
                    "bindings",
                    "body",
                    "headers",
                    "payload",
                ]
                .iter()
                .any(|name| normalized.contains(name))
                {
                    *field = serde_json::Value::Null;
                } else {
                    redact(field);
                }
            }
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(redact),
        _ => {}
    }
}

impl Default for Storage {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn test_storage_store_and_get() {
        let storage = Storage::new();
        let entry = Entry::new(EntryType::Request, json!({"method": "GET", "path": "/"}));
        let id = entry.id.clone();

        storage.store(entry).await;

        let retrieved = storage.get(&id).await;
        assert!(retrieved.is_some());
        assert_eq!(retrieved.unwrap().content["method"], "GET");
    }

    #[tokio::test]
    async fn test_storage_all() {
        let storage = Storage::new();

        storage
            .store(Entry::new(EntryType::Request, json!({})))
            .await;
        storage.store(Entry::new(EntryType::Query, json!({}))).await;
        storage
            .store(Entry::new(EntryType::Exception, json!({})))
            .await;

        let all = storage.all().await;
        assert_eq!(all.len(), 3);
    }

    #[tokio::test]
    async fn test_storage_by_type() {
        let storage = Storage::new();

        storage
            .store(Entry::new(EntryType::Request, json!({})))
            .await;
        storage
            .store(Entry::new(EntryType::Request, json!({})))
            .await;
        storage.store(Entry::new(EntryType::Query, json!({}))).await;

        let requests = storage.by_type(EntryType::Request).await;
        assert_eq!(requests.len(), 2);

        let queries = storage.by_type(EntryType::Query).await;
        assert_eq!(queries.len(), 1);
    }

    #[tokio::test]
    async fn test_storage_count() {
        let storage = Storage::new();

        storage
            .store(Entry::new(EntryType::Request, json!({})))
            .await;
        storage
            .store(Entry::new(EntryType::Request, json!({})))
            .await;
        storage.store(Entry::new(EntryType::Query, json!({}))).await;

        assert_eq!(storage.count(None).await, 3);
        assert_eq!(storage.count(Some(EntryType::Request)).await, 2);
        assert_eq!(storage.count(Some(EntryType::Query)).await, 1);
        assert_eq!(storage.count(Some(EntryType::Exception)).await, 0);
    }

    #[tokio::test]
    async fn test_storage_pagination() {
        let storage = Storage::new();

        // Create 25 entries
        for _ in 0..25 {
            storage
                .store(Entry::new(EntryType::Request, json!({})))
                .await;
        }

        let (page1, total) = storage.paginate(None, 0, 10).await;
        assert_eq!(page1.len(), 10);
        assert_eq!(total, 25);

        let (page2, _) = storage.paginate(None, 1, 10).await;
        assert_eq!(page2.len(), 10);

        let (page3, _) = storage.paginate(None, 2, 10).await;
        assert_eq!(page3.len(), 5);
    }

    #[tokio::test]
    async fn test_storage_pagination_by_type() {
        let storage = Storage::new();

        for _ in 0..15 {
            storage
                .store(Entry::new(EntryType::Request, json!({})))
                .await;
        }
        for _ in 0..10 {
            storage.store(Entry::new(EntryType::Query, json!({}))).await;
        }

        let (requests, total) = storage.paginate(Some(EntryType::Request), 0, 10).await;
        assert_eq!(requests.len(), 10);
        assert_eq!(total, 15);

        let (queries, total) = storage.paginate(Some(EntryType::Query), 0, 10).await;
        assert_eq!(queries.len(), 10);
        assert_eq!(total, 10);
    }

    #[tokio::test]
    async fn test_storage_prune() {
        let storage = Storage::new();

        // Create entries with different timestamps
        let old_entry = Entry {
            id: Uuid::new_v4().to_string(),
            entry_type: EntryType::Request,
            content: json!({}),
            created_at: Timestamp::now() - SignedDuration::from_hours(48),
            tags: vec![],
        };

        let new_entry = Entry::new(EntryType::Request, json!({}));

        storage.store(old_entry).await;
        storage.store(new_entry).await;

        assert_eq!(storage.count(None).await, 2);

        // Prune entries older than 24 hours
        storage.prune(24).await;

        assert_eq!(storage.count(None).await, 1);
    }

    #[tokio::test]
    async fn test_storage_clear() {
        let storage = Storage::new();

        storage
            .store(Entry::new(EntryType::Request, json!({})))
            .await;
        storage.store(Entry::new(EntryType::Query, json!({}))).await;
        storage
            .store(Entry::new(EntryType::Exception, json!({})))
            .await;

        assert_eq!(storage.count(None).await, 3);

        storage.clear().await;

        assert_eq!(storage.count(None).await, 0);
    }

    #[tokio::test]
    async fn test_entry_with_tags() {
        let storage = Storage::new();

        let entry = Entry::new(EntryType::Request, json!({}))
            .with_tag("slow")
            .with_tag("api");

        assert_eq!(entry.tags.len(), 2);
        assert!(entry.tags.contains(&"slow".to_string()));
        assert!(entry.tags.contains(&"api".to_string()));

        storage.store(entry).await;
    }

    #[tokio::test]
    async fn test_entry_with_multiple_tags() {
        let entry = Entry::new(EntryType::Request, json!({})).with_tags(vec![
            "tag1".to_string(),
            "tag2".to_string(),
            "tag3".to_string(),
        ]);

        assert_eq!(entry.tags.len(), 3);
    }

    #[tokio::test]
    async fn test_storage_get_nonexistent() {
        let storage = Storage::new();
        let result = storage.get("nonexistent-id").await;
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn test_storage_sorted_by_created_at() {
        let storage = Storage::new();

        // Add entries with slight delays to ensure different timestamps
        storage
            .store(Entry::new(EntryType::Request, json!({"order": 1})))
            .await;
        tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;
        storage
            .store(Entry::new(EntryType::Request, json!({"order": 2})))
            .await;
        tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;
        storage
            .store(Entry::new(EntryType::Request, json!({"order": 3})))
            .await;

        let all = storage.all().await;
        // Should be sorted newest first
        assert_eq!(all[0].content["order"], 3);
        assert_eq!(all[1].content["order"], 2);
        assert_eq!(all[2].content["order"], 1);
    }

    #[tokio::test]
    async fn replacements_expiry_and_eviction_keep_indexes_consistent() {
        let mut storage = Storage::with_capacity(2);
        let mut item = Entry::new(EntryType::Request, json!({}));
        item.created_at -= SignedDuration::from_hours(3);
        storage.store(item.clone()).await;
        item.entry_type = EntryType::Query;
        storage.store(item.clone()).await;
        assert_eq!(storage.count(Some(EntryType::Request)).await, 0);
        assert_eq!(storage.count(Some(EntryType::Query)).await, 1);
        for _ in 0..2 {
            storage.store(Entry::new(EntryType::Mail, json!({}))).await;
        }
        assert!(storage.get(&item.id).await.is_none());
        let (entries, total) = storage.paginate(None, usize::MAX, usize::MAX).await;
        assert!(entries.is_empty());
        assert_eq!(total, 2);
        storage.set_retention(1);
        storage.clear().await;
        storage.store(item.clone()).await;
        assert_eq!(storage.count(None).await, 0);
        assert!(storage.get(&item.id).await.is_none());
    }
}
